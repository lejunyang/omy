//! `omy decrypt` 往哪写、从哪读、缺了怎么办。
//!
//! 走真实二进制：这几条守的是「命令成功退出，磁盘上的东西却不对」。

#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::arithmetic_side_effects)]

mod common;

use common::{Dir, encrypt, omy, text};
use std::path::Path;
use std::process::Output;

fn decrypt(cwd: &Path, args: &[&str]) -> Output {
    let mut all = vec!["decrypt", "--password-env", "OMY_TEST_PW"];
    all.extend_from_slice(args);
    omy(cwd, &all)
}

/// 可复现、不重复的内容。
fn bytes(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        })
        .collect()
}

#[test]
fn existing_files_are_not_overwritten_without_force() {
    let d = Dir::new("dec-exists");
    d.write("note.txt", b"old");
    d.write("dir/a.txt", b"old");
    d.write("tree/a.txt", b"old");
    assert!(encrypt(&d.0, &["note.txt"]).status.success());
    assert!(encrypt(&d.0, &["--mode", "container", "dir"]).status.success());
    assert!(encrypt(&d.0, &["--mode", "tree", "--output-dir", "enc", "tree"]).status.success());
    let tree = std::fs::read_dir(d.0.join("enc")).unwrap().next().unwrap().unwrap().path();
    let tree = tree.to_str().unwrap();
    // 用户在加密之后又改过这几个文件
    d.write("note.txt", b"newer");
    d.write("dir/a.txt", b"newer");
    d.write("tree/a.txt", b"newer");

    for (args, victim) in [
        (vec!["note.txt.omy"], "note.txt"),
        (vec!["dir.omy"], "dir/a.txt"),
        (vec!["--output-dir", ".", tree], "tree/a.txt"),
    ] {
        let o = decrypt(&d.0, &args);
        assert!(!o.status.success(), "{victim}：目标已存在必须报错");
        assert!(text(&o).contains("--force"), "要告诉用户怎么确认：{}", text(&o));
        assert_eq!(std::fs::read(d.0.join(victim)).unwrap(), b"newer", "{victim} 不能被动过");

        let mut forced = vec!["--force"];
        forced.extend(args);
        let o = decrypt(&d.0, &forced);
        assert!(o.status.success(), "{}", text(&o));
        assert_eq!(std::fs::read(d.0.join(victim)).unwrap(), b"old");
    }
}

/// 不这样会怎样：两个目录里各有一份 `note.txt.omy`，解到同一处时只剩后一份，
/// 退出码还是 0。加不加 `--force` 都一样，它不表示愿意丢掉这一批里的东西。
#[test]
fn two_inputs_may_not_land_on_the_same_file() {
    let d = Dir::new("dec-clash");
    d.write("a/note.txt", b"first");
    d.write("b/note.txt", b"second");
    assert!(encrypt(&d.0, &["a/note.txt", "b/note.txt"]).status.success());
    let o = decrypt(&d.0, &["--force", "--output-dir", "out", "a/note.txt.omy", "b/note.txt.omy"]);
    assert!(!o.status.success(), "{}", text(&o));
    assert_eq!(std::fs::read(d.0.join("out/note.txt")).unwrap(), b"first");
}

/// 不这样会怎样：切过分片、改了内容又重新加密，解出来的却是分片里的旧内容。
#[test]
fn the_named_file_wins_over_stale_shards_next_to_it() {
    let d = Dir::new("dec-stale");
    d.write("a.txt", b"old content");
    assert!(encrypt(&d.0, &["a.txt"]).status.success());
    assert!(omy(&d.0, &["shard", "split", "--size", "1K", "a.txt.omy"]).status.success());
    d.write("a.txt", b"new content");
    assert!(encrypt(&d.0, &["--force", "a.txt"]).status.success());

    let o = decrypt(&d.0, &["-o", "out.txt", "a.txt.omy"]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(std::fs::read(d.0.join("out.txt")).unwrap(), b"new content");

    // 点名要分片的，照样给分片
    let o = decrypt(&d.0, &["-o", "from-shards.txt", "a.txt.omy.000"]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(std::fs::read(d.0.join("from-shards.txt")).unwrap(), b"old content");
}

#[test]
fn missing_shards_need_an_explicit_ok_and_then_give_the_rest() {
    let d = Dir::new("dec-missing");
    let data = bytes(1 << 20, 7);
    d.write("a.bin", &data);
    assert!(encrypt(&d.0, &["--chunk-size", "64K", "a.bin"]).status.success());
    assert!(omy(&d.0, &["shard", "split", "--size", "200K", "--remove-source", "a.bin.omy"]).status.success());
    std::fs::remove_file(d.0.join("a.bin.omy.002")).unwrap();

    let o = decrypt(&d.0, &["-o", "out.bin", "a.bin.omy"]);
    assert_eq!(o.status.code(), Some(6), "缺片的退出码是约定好的：{}", text(&o));
    assert!(!d.0.join("out.bin").exists(), "没同意要残缺结果，就不该留下文件");

    let o = decrypt(&d.0, &["--ignore-missing-shards", "-o", "out.bin", "a.bin.omy.000"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("填零"), "必须说清输出是残缺的：{}", text(&o));
    let out = std::fs::read(d.0.join("out.bin")).unwrap();
    assert_eq!(out.len(), data.len());
    assert!(out[..300 << 10] == data[..300 << 10] && out[700 << 10..] == data[700 << 10..], "缺口之外要完整");
    assert!(out != data);
}

/// 不这样会怎样：文件夹里坏了一个文件，要么其余的全都不给，要么悄悄少一个
/// 而退出码是 0。
#[test]
fn a_damaged_file_is_reported_and_the_rest_restored() {
    let d = Dir::new("dec-damaged");
    d.write("src/a.txt", &bytes(5000, 1));
    d.write("src/b.txt", &bytes(9000, 2));
    assert!(encrypt(&d.0, &["--mode", "tree", "--output-dir", "enc", "src"]).status.success());
    let tree = std::fs::read_dir(d.0.join("enc")).unwrap().next().unwrap().unwrap().path();
    let small = std::fs::read_dir(&tree)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "omy"))
        .min_by_key(|p| p.metadata().unwrap().len())
        .unwrap();
    let mut raw = std::fs::read(&small).unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 1;
    std::fs::write(&small, raw).unwrap();
    let tree = tree.to_str().unwrap();

    let before = std::fs::read_dir(d.0.join("enc")).unwrap().count();
    let o = decrypt(&d.0, &["--verify-only", tree]);
    assert_eq!(o.status.code(), Some(4), "{}", text(&o));
    assert_eq!(std::fs::read_dir(d.0.join("enc")).unwrap().count(), before, "校验不该留下东西");

    let o = decrypt(&d.0, &["--output-dir", "out", tree]);
    assert_eq!(o.status.code(), Some(4), "{}", text(&o));
    assert!(!d.0.join("out/src/a.txt").exists());
    assert_eq!(std::fs::read(d.0.join("out/src/b.txt")).unwrap(), bytes(9000, 2));
}

/// `verify` 的退出码分得清「密码不对」「文件坏了」「读不到文件」。
///
/// 不这样会怎样：备份脚本拿错密码时收到「文件损坏」，用户以为备份毁了。
#[test]
fn verify_tells_a_wrong_password_from_a_damaged_file() {
    let d = Dir::new("verify-code");
    d.write("a.txt", &bytes(4000, 7));
    assert!(encrypt(&d.0, &["a.txt"]).status.success());
    d.write("wrong.txt", b"not this one");
    let mut damaged = std::fs::read(d.0.join("a.txt.omy")).unwrap();
    let last = damaged.len() - 40;
    damaged[last] ^= 1;
    d.write("bad.omy", &damaged);

    let code = |pw: &[&str], files: &[&str]| {
        omy(&d.0, &[&["verify"], pw, files].concat()).status.code()
    };
    let right = ["--password-env", "OMY_TEST_PW"];
    let wrong = ["--password-file", "wrong.txt"];
    assert_eq!(code(&right, &["a.txt.omy"]), Some(0));
    assert_eq!(code(&wrong, &["a.txt.omy"]), Some(3));
    assert_eq!(code(&right, &["bad.omy"]), Some(4));
    assert_eq!(code(&right, &["nosuch.omy"]), Some(1));
    // 几个文件各有各的问题时，报最严重的
    assert_eq!(code(&right, &["nosuch.omy", "bad.omy", "a.txt.omy"]), Some(4));
}
