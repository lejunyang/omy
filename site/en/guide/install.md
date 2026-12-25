---
title: Installation
---

# Installation

omy has two front ends: the `omy` command line tool and the `omy-gui` graphical interface. Installing just one is fine.

::: info Tested platforms
The steps below have been tested on **Windows**, **Android**, and **macOS (Apple Silicon)**. **Linux and macOS (Intel) are not yet real-machine verified** — the code paths exist and are built in CI, but have never been exercised on real machines, so trust the actual error output over this page there.
:::

## Option 1: download a prebuilt artifact

Each release attaches artifacts for every platform to [GitHub Releases](https://github.com/lejunyang/omy/releases) (a build failure on any platform aborts the release, so either every file below is present or there is no release at all):

| Platform | Artifact | Notes |
|---|---|---|
| Windows | `omy-<version>-x86_64-pc-windows-msvc.zip` | Contains `omy.exe`, `omy-gui.exe`, and a bundled FFmpeg; unzip and run |
| Linux x86_64 GUI | `*.deb` / `*.rpm` / `*.AppImage` | Bundled FFmpeg |
| macOS (Apple Silicon) | `omy-<version>-aarch64-apple-darwin.tar.gz` | Contains `omy`, `omy-gui`, and a bundled FFmpeg; unzip and run |
| macOS (Intel) | `omy-<version>-x86_64-apple-darwin.tar.gz` | Same as above |
| Android ARM64 | `omy-<version>-android-arm64.apk` | GUI, `arm64-v8a`, **unsigned** |
| Android x64 | `omy-<version>-android-x64.apk` | GUI, `x86_64`, **unsigned** |

Every desktop target also has a standalone CLI archive containing only `omy`
(`omy.exe` on Windows) and the README, without FFmpeg:

| Platform | Standalone CLI artifact |
|---|---|
| Windows x86_64 | `omy-<version>-x86_64-pc-windows-msvc-cli.zip` |
| macOS Apple Silicon | `omy-<version>-aarch64-apple-darwin-cli.tar.gz` |
| macOS Intel | `omy-<version>-x86_64-apple-darwin-cli.tar.gz` |
| Linux x86_64 (glibc) | `omy-<version>-x86_64-unknown-linux-gnu-cli.tar.gz` |
| Linux ARM64 (glibc) | `omy-<version>-aarch64-unknown-linux-gnu-cli.tar.gz` |
| Linux x86_64 (musl) | `omy-<version>-x86_64-unknown-linux-musl-cli.tar.gz` |
| Linux ARM64 (musl) | `omy-<version>-aarch64-unknown-linux-musl-cli.tar.gz` |

The Linux GNU CLI and GUI packages are built on Ubuntu 22.04 (glibc 2.35).
For Alpine and other musl systems, choose the musl CLI matching your CPU. It is
statically linked and needs neither glibc nor a system libdbus shared library.
Saving remote-location credentials still requires running D-Bus and a Secret
Service provider such as GNOME Keyring; missing services produce an explicit error.

The Linux and macOS (Intel) artifacts are compiled and packaged in CI but have not been exercised on real machines; Windows, Android, and macOS (Apple Silicon) have been tested.

### Check the download

Releases after 0.0.1 include `SHA256SUMS.txt` with the SHA-256 of every file. Put it in the same folder as the download and check:

```bash
# Linux
sha256sum -c SHA256SUMS.txt --ignore-missing
# macOS: compare the result with the matching line in the file
shasum -a 256 omy-*.tar.gz
```

```powershell
# Windows: compare the result with the matching line in the file (letter case does not matter)
Get-FileHash .\omy-*.zip -Algorithm SHA256
```

A match means the download is intact and is the same file as on the release page.

Put the `omy` executable (`omy.exe` on Windows) anywhere on your `PATH`, then check it:

```bash
omy --version
omy doctor
```

`omy doctor` reports what this machine can actually do — whether AES hardware acceleration exists, whether FFmpeg was found, and the measured cost of each KDF profile. Run it once after installing; it is more reliable than any documentation.

## Option 2: install with cargo

::: warning Not published to crates.io yet
As of now `omy-cli` and the other packages are **not on crates.io** (the registry returns 404). The command below only works once the first version is published. Use option 1 or 3 for the time being.
:::

After publication:

```bash
cargo install omy-cli
```

The installed binary is named `omy`, not `omy-cli`.

## Option 3: build from source

Requires Rust 1.88 or newer because `grammers-mtsender`'s DNS dependencies need
1.88, which is higher than edition 2024's own 1.85 floor.

```bash
git clone https://github.com/lejunyang/omy.git
cd omy

# CLI only
cargo build --release -p omy-cli
# Artifact at target/release/omy (omy.exe on Windows)
```

The GUI additionally needs Node.js and a package manager, because the interface is built with Vue 3 and Vite:

```bash
cargo build --release -p omy-gui
```

The build script installs frontend dependencies and builds them when the output is missing, so a fresh clone works with just that command.

::: tip Which package manager the frontend uses
`build.rs` follows whichever lockfile is present: `pnpm-lock.yaml` means pnpm, `package-lock.json` means npm, `yarn.lock` means yarn. This repository ships a pnpm lockfile. Mixing them produces two dependency trees fighting each other.
:::

For per-platform system dependencies and Android packaging, see [Building from source](/en/guide/building).

## FFmpeg

**The combined Windows and macOS archives ship with FFmpeg** — unzip and it works, no separate install. It lives in the `ffmpeg/` subdirectory inside the archive (`ffmpeg\` on Windows) and is our own trimmed build (with H.264 / HEVC / VP8 / VP9 / AV1 decoders), depending on nothing beyond the system libraries.

The Linux GUI packages (deb/rpm/AppImage) also bundle FFmpeg. Standalone CLI archives on every platform and Android ship **without** FFmpeg and need their own install.

Without FFmpeg, encryption, decryption, sharding and sharing all work normally; only these features are unavailable:

- Video thumbnails (image thumbnails need no FFmpeg — they go through the pure-Rust image crate)
- Media metadata probing and playback tiering
- Converting videos before encryption (to MP4, or compressing them)

### Using your own FFmpeg

Bundled does not mean locked in. omy looks for `ffprobe` and `ffmpeg` in this order:

1. The `OMY_FFPROBE` / `OMY_FFMPEG` environment variables (pointing at the executable itself, not a directory)
2. A set of candidate directories, including the bundled `ffmpeg\` and `ffmpeg\bin`
3. `PATH`

The environment variables come first, so pointing them at your own build is enough; overwriting the files in `ffmpeg\` works too.

::: warning A wrong environment variable does not silently fall back
If `OMY_FFMPEG` points at a path that does not exist, omy will not quietly ignore it and search `PATH` instead — that would let you believe your setting took effect.
:::

Confirm with `omy doctor`, which prints the version it actually found.

::: tip On codec patents
The bundled FFmpeg includes H.264 / HEVC decoders, which are covered by patents. omy distributes this build under LGPL-2.1+, but grants **no codec patent licence**. Personal use is generally unaffected; evaluate for yourself before redistributing commercially or publishing to an app store.
:::

## Android

The Android build is the GUI, with the same encryption, decryption and browsing
as the desktop. Only 64-bit APKs are published: choose `android-arm64.apk` for
ARM64 devices or `android-x64.apk` for x86_64 devices and emulators. Each archive
contains one ABI; there are no 32-bit or universal APKs. Published APKs are
unsigned: sign the APK yourself and allow installation from unknown sources.

Note that Android has no FFmpeg, so video thumbnails and converting videos before encryption are unavailable, and there is no trash either — the `trash` crate provides no implementation on that platform, so "move to trash" is greyed out and only permanent deletion is available, after a confirmation.

## Next

- [Getting started](/en/guide/getting-started)
- [Configuration file](/en/guide/configuration)
