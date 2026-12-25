//! `omy encrypt` 处置原件与输出路径的端到端回归。
//!
//! 走真实二进制而不是调内部函数：这几条守的都是「命令成功退出、文件却没了」，
//! 只有从用户敲命令的那一层看才算数。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// 每个用例独立的目录，结束时删掉。
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("omy-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("建目录");
        Self(d)
    }
    fn write(&self, rel: &str, data: &[u8]) -> PathBuf {
        let p = self.0.join(rel);
        std::fs::create_dir_all(p.parent().expect("父目录")).expect("建目录");
        std::fs::write(&p, data).expect("写文件");
        p
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn omy(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_omy"))
        .current_dir(cwd)
        .env("OMY_TEST_PW", "correct horse")
        .args(args)
        .output()
        .expect("启动 omy")
}

fn encrypt(cwd: &Path, args: &[&str]) -> Output {
    let mut all = vec![
        "encrypt", "--password-env", "OMY_TEST_PW", "--kdf-profile", "interactive", "--yes",
    ];
    all.extend_from_slice(args);
    omy(cwd, &all)
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

/// 正常情况下「删原件」必须真的删，而且密文能还原。
///
/// 不这样会怎样：下面几条都在验证「不删」，把功能写成永远不删也能全绿。
#[test]
fn delete_original_works_when_everything_is_encrypted() {
    let d = Dir::new("ok");
    d.write("photos/a.jpg", b"aaa");
    d.write("photos/sub/b.jpg", b"bbb");
    for mode in ["container", "tree"] {
        let src = format!("{mode}-src");
        std::fs::create_dir_all(d.0.join(&src).join("sub")).expect("建目录");
        std::fs::write(d.0.join(&src).join("sub/x"), mode).expect("写");
        let o = encrypt(&d.0, &["--mode", mode, "--original", "delete", "--output-dir", "out", &src]);
        assert!(o.status.success(), "{}", text(&o));
        assert!(!d.0.join(&src).exists(), "{mode}：原目录应当已删除");
    }
    let o = encrypt(&d.0, &["--original", "delete", "photos"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = omy(&d.0, &["decrypt", "--password-env", "OMY_TEST_PW", "photos.omy"]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(std::fs::read(d.0.join("photos/sub/b.jpg")).expect("读"), b"bbb");
}

/// 文件夹里有没加密进去的东西时，原目录必须留着，`--json` 也要说出来。
///
/// 不这样会怎样：校验只查「包里有的」，跳过的文件随原目录一起删掉，没有任何
/// 副本；加了 `--json` 连警告都没有，备份脚本拿到的是退出码 0。
#[cfg(unix)]
#[test]
fn skipped_entries_keep_the_original() {
    for mode in ["container", "tree"] {
        let d = Dir::new(&format!("skip-{mode}"));
        d.write("data/a.txt", b"a");
        // 套接字两种模式都存不下；用它而不是「没有读权限的文件」，因为 CI 可能以 root 跑
        let sock = d.0.join("data/live.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).expect("建套接字");

        let o = encrypt(&d.0, &["--mode", mode, "--original", "delete", "data"]);
        assert!(!o.status.success(), "{mode}：有东西没加密进去却报成功");
        assert!(text(&o).contains("live.sock"), "{mode}：要点名是哪一个\n{}", text(&o));
        assert!(d.0.join("data/a.txt").exists(), "{mode}：原目录必须保留");
        assert!(sock.exists());

        let o = encrypt(&d.0, &["--json", "--mode", mode, "--output-dir", "o2", "data"]);
        assert!(o.status.success(), "{}", text(&o));
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).expect("合法 JSON");
        let path = v.pointer("/files/0/skipped/0/path").and_then(serde_json::Value::as_str);
        assert_eq!(path, Some("live.sock"), "{v}");
    }
}

/// 两个同名文件加密到同一目录：必须在动手之前就拒绝，两个原件都在。
///
/// 不这样会怎样：第二份密文盖掉第一份，两个原件都删了，输出还是两行成功。
#[test]
fn colliding_outputs_are_rejected_up_front() {
    let d = Dir::new("collide");
    let a = d.write("2023/cover.jpg", b"2023");
    let b = d.write("2024/cover.jpg", b"2024");
    for extra in [&["--original", "delete"][..], &["--force", "--original", "delete"][..]] {
        let mut args = vec!["--output-dir", "out", "2023/cover.jpg", "2024/cover.jpg"];
        args.extend_from_slice(extra);
        let o = encrypt(&d.0, &args);
        assert!(!o.status.success(), "撞名必须报错，--force 也不例外");
        assert!(a.exists() && b.exists());
        assert!(!d.0.join("out/cover.jpg.omy").exists(), "应当在写任何东西之前就拒绝");
    }
}

/// 已有的密文默认不覆盖，`--force` 才覆盖。
///
/// 不这样会怎样：目录里那份旧密文可能是另一个密码的另一份内容，被静默换掉。
#[test]
fn existing_output_needs_force() {
    let d = Dir::new("exists");
    d.write("a.txt", b"new");
    let out = d.write("a.txt.omy", b"someone else's ciphertext");
    let o = encrypt(&d.0, &["a.txt"]);
    assert!(!o.status.success());
    assert_eq!(std::fs::read(&out).expect("读"), b"someone else's ciphertext");

    let o = encrypt(&d.0, &["--force", "a.txt"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(std::fs::read(&out).expect("读").starts_with(b"OMYFILE"));
}

/// 在目录里面敲 `omy encrypt .`：密文写在目录旁边、用目录的真名。
///
/// 不这样会怎样：产物叫 `folder.omy` 且落在目录里面，加上 `--original delete`
/// 就会把原件和密文一起清空。
#[test]
fn dot_means_the_directory_itself() {
    let d = Dir::new("dot");
    d.write("photos/a.jpg", b"aaa");
    let cwd = d.0.join("photos");
    let o = encrypt(&cwd, &["."]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(d.0.join("photos.omy").exists());
    assert!(!cwd.join("folder.omy").exists());
    assert!(cwd.join("a.jpg").exists());
}

/// 密文落在要删除的目录里面时必须拒绝；树形模式不删原件也要拒绝。
///
/// 不这样会怎样：删目录把刚写好的密文一起删掉，两份都没了。树形模式边遍历边
/// 往里写，会把自己的产物一层层再加密下去。
#[test]
fn output_inside_the_input_is_rejected() {
    let d = Dir::new("inside");
    let a = d.write("photos/a.jpg", b"aaa");
    for args in [
        &["--original", "delete", "--output-dir", "photos", "photos"][..],
        &["--original", "delete", "-o", "photos/x.omy", "photos"][..],
        &["--original", "delete", "--output-dir", "photos/new/deep", "photos"][..],
        &["--mode", "tree", "--output-dir", "photos", "photos"][..],
    ] {
        let o = encrypt(&d.0, args);
        assert!(!o.status.success(), "{args:?} 应当被拒绝");
        assert!(a.exists(), "{args:?}：原件必须还在");
        assert_eq!(std::fs::read_dir(d.0.join("photos")).expect("列").count(), 1);
    }
    // 不删原件时写进目录里只是不太整洁，不丢东西，继续允许
    let o = encrypt(&d.0, &["--output-dir", "photos", "photos"]);
    assert!(o.status.success(), "{}", text(&o));
}
