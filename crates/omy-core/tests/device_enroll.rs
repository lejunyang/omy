//! 启用免密：普通文件夹、加密文件夹与单个文件都要真的能用设备密钥打开。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::cast_possible_truncation)]

use omy_core::crypto::{Argon2Params, Kek};
use omy_core::devicekey::{kek_from_secret, plan_enroll};
use omy_core::file::{EncryptOptions, RandomMaterial, encrypt, open};
use std::path::{Path, PathBuf};

fn salt(seed: u8) -> [u8; 16] {
    core::array::from_fn(|i| (i as u8).wrapping_mul(13) ^ seed)
}

fn kek(pw: &str, salt: &[u8; 16]) -> Kek {
    Kek::from_password(pw.as_bytes(), salt, Argon2Params::TEST_WEAK).unwrap()
}

fn opts() -> EncryptOptions {
    EncryptOptions { argon2: Argon2Params::TEST_WEAK, ..EncryptOptions::default() }
}

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("omy-enroll-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn put(path: &Path, plain: &[u8], pw: &str, salt: &[u8; 16]) {
    let enc = encrypt(plain, &[kek(pw, salt)], salt, &opts(), &RandomMaterial::generate()).unwrap();
    std::fs::write(path, enc.bytes).unwrap();
}

fn read_with(path: &Path, k: &Kek) -> Option<Vec<u8>> {
    let bytes = std::fs::read(path).unwrap();
    open(&bytes, &[k.duplicate()]).ok().map(|o| o.decrypt_all(&bytes).unwrap())
}

#[test]
fn a_plain_folder_enrolls_every_vault_the_password_opens() {
    let dir = tmp("plain");
    let (s1, s2) = (salt(0x21), salt(0x65));
    let long: Vec<u8> = (0..900_000u32).map(|i| (i % 253) as u8).collect();
    put(&dir.join("a.omy"), &long, "pw", &s1);
    put(&dir.join("b.omy"), b"second vault", "pw", &s2);
    put(&dir.join("other.omy"), b"someone else", "different", &s1);
    std::fs::write(dir.join("note.txt"), b"not encrypted").unwrap();
    let src = dir.join("src");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::write(src.join("sub").join("deep.txt"), b"in a tree").unwrap();
    let tree = omy_core::tree::encrypt_tree(&src, &dir, &[kek("pw", &s1)], &s1, &opts(), None).unwrap();
    let other_before = std::fs::read(dir.join("other.omy")).unwrap();

    let plan = plan_enroll(&dir, b"pw").unwrap();
    // 不这样会怎样：只按第一个文件的盐处理，另一个库按了指纹也打不开
    assert_eq!(plan.vaults.len(), 2);
    assert_eq!(plan.skipped, vec![dir.join("other.omy")]);

    let secret: [u8; 32] = core::array::from_fn(|i| (i as u8).wrapping_mul(7) ^ 0x3D);
    let mut changed = 0;
    for v in &plan.vaults {
        let rep = v.enroll(&kek_from_secret(&secret, &v.vault_salt));
        assert!(rep.is_complete(), "{:?}", rep.failed);
        changed += rep.changed;
    }
    assert_eq!(changed, 3);

    // 不这样会怎样：早先单文件只写回头部，内容被截断；普通文件夹则当成加密
    // 文件夹处理而直接失败，但密钥已经存下，界面显示「已启用」
    let (d1, d2) = (kek_from_secret(&secret, &s1), kek_from_secret(&secret, &s2));
    assert!(read_with(&dir.join("a.omy"), &d1).unwrap() == long);
    assert!(read_with(&dir.join("a.omy"), &kek("pw", &s1)).unwrap() == long);
    assert_eq!(read_with(&dir.join("b.omy"), &d2).unwrap(), b"second vault");
    assert_eq!(std::fs::read(dir.join("other.omy")).unwrap(), other_before);
    let inner = omy_core::tree::find_any_file(&tree.root).unwrap();
    assert_eq!(read_with(&inner, &d1).unwrap(), b"in a tree");

    // 再启用一次不能多占槽位，否则几次之后就满了
    let again = plan_enroll(&dir, b"pw").unwrap();
    for _ in 0..8 {
        for v in &again.vaults {
            assert!(v.enroll(&kek_from_secret(&secret, &v.vault_salt)).is_complete());
        }
    }
    assert!(read_with(&dir.join("a.omy"), &kek("pw", &s1)).is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_wrong_password_plans_nothing_and_says_why() {
    let dir = tmp("wrong");
    assert!(plan_enroll(&dir, b"pw").unwrap().skipped.is_empty(), "空文件夹里没有加密文件");
    put(&dir.join("a.omy"), b"x", "pw", &salt(3));
    let plan = plan_enroll(&dir, b"typo").unwrap();
    assert!(plan.vaults.is_empty());
    assert_eq!(plan.skipped.len(), 1, "有加密文件而密码不对，与没有加密文件是两回事");
    let _ = std::fs::remove_dir_all(&dir);
}
