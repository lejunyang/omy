//! 命令行端到端用例共用的脚手架。

// 每个测试文件单独编译一份，各自只用到其中几个
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// 每个用例独立的目录，结束时删掉。
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("omy-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("建目录");
        Self(d)
    }
    pub fn write(&self, rel: &str, data: &[u8]) -> PathBuf {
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

pub fn omy(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_omy"))
        .current_dir(cwd)
        .env("OMY_TEST_PW", "correct horse")
        .args(args)
        .output()
        .expect("启动 omy")
}

pub fn encrypt(cwd: &Path, args: &[&str]) -> Output {
    let mut all = vec![
        "encrypt", "--password-env", "OMY_TEST_PW", "--kdf-profile", "interactive", "--yes",
    ];
    all.extend_from_slice(args);
    omy(cwd, &all)
}

pub fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}
