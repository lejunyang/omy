//! `omy share` 两端走一遍：配对、共享、取回、吊销。
//!
//! 只监听回环、不广播，不碰真实局域网。

#![allow(clippy::panic, clippy::indexing_slicing)]

mod common;

use common::{Dir, encrypt, omy, text};
use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// 结束时一定杀掉，免得断言失败后留下一个占着端口的进程。
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 后台启动，返回进程与它打印的第一份 JSON 结果。
fn start(cwd: &Path, args: &[&str]) -> (Running, serde_json::Value) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_omy"))
        .current_dir(cwd)
        .env("OMY_TEST_PW", "correct horse")
        .arg("--json")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("启动 omy");
    let out = child.stdout.take().expect("标准输出");
    let running = Running(child);
    let mut json = String::new();
    let mut lines = BufReader::new(out).lines();
    while let Some(line) = lines.next() {
        json.push_str(&line.expect("读输出"));
        if let Ok(v) = serde_json::from_str(&json) {
            // 接着把后面的输出读掉：读的一端没了，它再打印就会崩溃
            std::thread::spawn(move || lines.for_each(drop));
            return (running, v);
        }
    }
    panic!("进程没给出结果就退出了：{json}");
}

#[test]
fn pair_share_fetch_then_revoke_while_sharing() {
    let d = Dir::new("share");
    let pw = ["--password-env", "OMY_TEST_PW"];
    // 大于单条消息上限，取回时必须分多次读
    let body: Vec<u8> = (0..200_000u32).flat_map(u32::to_le_bytes).collect();
    d.write("shared/big.bin", &body);
    assert!(encrypt(&d.0, &["shared/big.bin"]).status.success());

    let (host, shown) = start(&d.0, &["share", "pair", "--listen", "--store", "host.omy", pw[0], pw[1]]);
    let port = shown["port"].as_u64().expect("端口");
    d.write("pin.txt", shown["pin"].as_str().expect("配对码").as_bytes());
    let addr = format!("127.0.0.1:{port}");
    let o = omy(&d.0, &["--json", "share", "pair", &addr, "--pin-file", "pin.txt", "--store", "guest.omy", pw[0], pw[1]]);
    assert!(o.status.success(), "{}", text(&o));
    let host_fp = serde_json::from_slice::<serde_json::Value>(&o.stdout).expect("JSON")["fingerprint"]
        .as_str()
        .expect("指纹")
        .to_owned();
    let mut host = host;
    assert!(host.0.wait().expect("等待").success(), "展示配对码的一侧也要成功并存盘");

    let (_serving, up) = start(
        &d.0,
        &["share", "serve", "shared", "--local-only", "--no-advertise", "--store", "host.omy", pw[0], pw[1]],
    );
    let addr = up["listening"].as_str().expect("地址").to_owned();
    let connect = |dest: &str| {
        omy(&d.0, &["share", "connect", &host_fp, "--addr", &addr, "--fetch", dest, "--store", "guest.omy", pw[0], pw[1]])
    };
    let o = connect("got");
    assert!(o.status.success(), "{}", text(&o));
    let got = std::fs::read_dir(d.0.join("got")).expect("目录").next().expect("文件").expect("条目").path();
    assert_eq!(
        std::fs::read(got).expect("读"),
        std::fs::read(d.0.join("shared/big.bin.omy")).expect("读"),
        "取回的必须与原密文逐字节相同"
    );

    // 共享还开着，另一条命令吊销对方。不这样会怎样：要等重启共享才生效
    let o = omy(&d.0, &["--json", "share", "devices", "list", "--store", "host.omy", pw[0], pw[1]]);
    let list: serde_json::Value = serde_json::from_slice(&o.stdout).expect("JSON");
    let guest_fp = list["devices"][0]["fingerprint"].as_str().unwrap_or_else(|| panic!("{}", text(&o))).to_owned();
    let o = omy(&d.0, &["share", "devices", "revoke", &guest_fp, "--store", "host.omy", pw[0], pw[1]]);
    assert!(o.status.success(), "{}", text(&o));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let o = connect("again");
        if !o.status.success() {
            assert!(text(&o).contains("重新配对"), "要说是授权没了，而不是连不上：{}", text(&o));
            break;
        }
        assert!(std::time::Instant::now() < deadline, "吊销之后一直还能连");
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}
