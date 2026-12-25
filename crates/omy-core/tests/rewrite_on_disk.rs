//! 改密码与重新加密都直接改磁盘上的文件，内存占用不随文件大小增长。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::cast_possible_truncation)]

use omy_core::crypto::{Argon2Params, Kek};
use omy_core::file::{EncryptOptions, RandomMaterial, encrypt, open};
use omy_core::keyslot::{Newcomer, OtherSlots, rewrite_slots_file};
use omy_core::reencrypt::rotate_file;

fn kek(pw: &str, salt: &[u8; 16]) -> Kek {
    Kek::from_password(pw.as_bytes(), salt, Argon2Params::TEST_WEAK).unwrap()
}

fn tmp(name: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("omy-rewrite-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn both_operations_keep_the_whole_payload() {
    let dir = tmp("both");
    let salt: [u8; 16] = core::array::from_fn(|i| (i as u8).wrapping_mul(11) ^ 0x47);
    // 跨过好几个解密窗口，且不是块大小的整数倍
    let plain: Vec<u8> = (0..9_000_123u32).map(|i| (i % 251) as u8).collect();
    for compress in [false, true] {
        let path = dir.join(format!("v-{compress}.omy"));
        let opts = EncryptOptions {
            filename: Some("长片.mp4".into()),
            compress,
            argon2: Argon2Params::TEST_WEAK,
            write_content_hash: true,
            ..EncryptOptions::default()
        };
        let enc = encrypt(&plain, &[kek("a", &salt)], &salt, &opts, &RandomMaterial::generate()).unwrap();
        std::fs::write(&path, &enc.bytes).unwrap();

        rewrite_slots_file(&path, &[kek("a", &salt)], &[kek("b", &salt)], OtherSlots::Carry, Newcomer::PASSWORD).unwrap();
        // 不这样会怎样：只读了头部就原样写回，文件被截成只剩头部，内容永久丢失
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), enc.bytes.len());
        assert!(open(&bytes, &[kek("b", &salt)]).unwrap().decrypt_all(&bytes).unwrap() == plain);

        let mut seen = 0;
        let mut tick = |done: u64, _total: u64| seen = done;
        rotate_file(&path, &[kek("b", &salt)], &[kek("c", &salt)], Some(&mut tick)).unwrap();
        assert_eq!(seen, plain.len() as u64, "进度要走到头");
        let bytes = std::fs::read(&path).unwrap();
        let opened = open(&bytes, &[kek("c", &salt)]).unwrap();
        assert_eq!(opened.filename().unwrap(), "长片.mp4");
        assert!(opened.decrypt_all(&bytes).unwrap() == plain);
        assert!(open(&bytes, &[kek("b", &salt)]).is_err());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_damaged_file_is_never_replaced_by_a_reencrypted_one() {
    let dir = tmp("damaged");
    let salt: [u8; 16] = core::array::from_fn(|i| (i as u8).wrapping_mul(3) ^ 0x19);
    let plain: Vec<u8> = (0..700_000u32).map(|i| (i % 241) as u8).collect();
    let opts = EncryptOptions { argon2: Argon2Params::TEST_WEAK, ..EncryptOptions::default() };
    let mut bytes = encrypt(&plain, &[kek("a", &salt)], &salt, &opts, &RandomMaterial::generate()).unwrap().bytes;
    let last = bytes.len() - 40;
    *bytes.get_mut(last).unwrap() ^= 1;
    let path = dir.join("bad.omy");
    std::fs::write(&path, &bytes).unwrap();
    assert!(rotate_file(&path, &[kek("a", &salt)], &[kek("b", &salt)], None).is_err());
    // 不这样会怎样：损坏的内容被新密钥重新签名，旧密文又被盖掉，再也查不出来
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "临时文件要清掉");
    let _ = std::fs::remove_dir_all(&dir);
}
