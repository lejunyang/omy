//! 分片选择与缺片还原：残留的旧片不能混进来，缺了片也要拿得回其余内容。
#![allow(clippy::indexing_slicing, clippy::cast_possible_truncation)]

use omy_core::crypto::{Argon2Params, Kek};
use omy_core::file::{self, EncryptOptions, RandomMaterial};
use omy_core::shard::{ShardSource, merge, pick_set, split};
use omy_core::source::{decrypt_salvage, decrypt_to_sink};

const CHUNK: usize = 64 * 1024;

fn kek() -> Kek {
    Kek::from_password(b"pw", b"shard-salvage-!!", Argon2Params::TEST_WEAK).expect("派生")
}

fn plain(n: usize) -> Vec<u8> {
    (0..n).map(|i| ((i % 249) as u8).wrapping_add(1)).collect()
}

/// 返回 (完整密文, 冗余头, uuid)。
fn encrypted(data: &[u8]) -> (Vec<u8>, Vec<u8>, [u8; 16]) {
    let opts = EncryptOptions {
        argon2: Argon2Params::TEST_WEAK,
        chunk_size: CHUNK as u32,
        ..EncryptOptions::default()
    };
    let f = file::encrypt(data, &[kek()], b"shard-salvage-!!", &opts, &RandomMaterial::generate())
        .expect("加密")
        .bytes;
    let h = file::peek_header(&f).expect("头部");
    let head = f[..h.header_len as usize].to_vec();
    (f, head, h.file_uuid)
}

#[test]
fn leftovers_of_an_earlier_split_are_ignored() {
    // 先切成很多小片，再改成大片：序号靠后的旧片还在原地，uuid 也相同。
    // 按文件名全收进来拼，得到的文件长度不对、必然损坏。
    let data = plain(CHUNK * 6);
    let (full, head, uuid) = encrypted(&data);
    let old = split(&full, &uuid, CHUNK, Some(&head)).expect("旧切分");
    let new = split(&full, &uuid, CHUNK * 3, Some(&head)).expect("新切分");
    assert!(old.len() > new.len(), "前提：旧片更多，才会有残留");
    let mut on_disk = new.clone();
    on_disk.extend(old[new.len()..].iter().cloned());
    assert!(merge(&on_disk).is_err(), "混在一起时不能静默拼出一个坏文件");

    let (set, ignored) = pick_set(on_disk).expect("挑选");
    assert_eq!(ignored, old.len() - new.len());
    assert_eq!(merge(&set).expect("合并"), full, "必须还原出完整密文");
}

#[test]
fn complete_shards_decrypt_without_being_merged_first() {
    let data = plain(CHUNK * 4 + 123);
    let (full, head, uuid) = encrypted(&data);
    // 片比头部还小时，头部会跨好几片
    for size in [100, CHUNK - 7, CHUNK * 3] {
        let parts = split(&full, &uuid, size, Some(&head)).expect("切分");
        let src = ShardSource::new(parts.clone()).expect("来源");
        let opened = file::open(src.head(), &[kek()]).expect("打开");
        let mut out = Vec::new();
        decrypt_to_sink(&src, &opened, &mut |b| { out.extend_from_slice(b); Ok(()) }, None).expect("解密");
        assert!(out == data, "片大小 {size} 时内容不一致");
    }
}

#[test]
fn missing_shards_only_cost_what_they_cover() {
    let data = plain(CHUNK * 8);
    let (full, head, uuid) = encrypted(&data);
    let parts = split(&full, &uuid, CHUNK * 2, Some(&head)).expect("切分");
    // 首片丢了要靠冗余头，中间丢了只影响中间
    for lost in [0usize, 1] {
        let mut have = parts.clone();
        have.remove(lost);
        let src = ShardSource::new(have).expect("缺片也要能打开");
        assert_eq!(src.missing(), [lost as u32]);
        let opened = file::open(src.head(), &[kek()]).expect("打开");
        assert!(
            decrypt_to_sink(&src, &opened, &mut |_| Ok(()), None).is_err(),
            "没有明说要残缺结果时必须失败，否则用户拿到坏文件还以为是好的"
        );
        let mut out = Vec::new();
        let holes = decrypt_salvage(&src, &opened, &mut |b| { out.extend_from_slice(b); Ok(()) }).expect("抢救");
        assert_eq!(out.len(), data.len(), "长度与位置不能变，否则后面的内容全部错位");
        assert_eq!(holes.len(), 1, "缺的是连续一段，应当合并成一个区间");
        let (at, len) = (holes[0].0 as usize, holes[0].1 as usize);
        assert!(len <= CHUNK * 4, "只该丢掉缺口碰到的那几块，实际丢了 {len}");
        assert!(out[at..at + len].iter().all(|b| *b == 0));
        assert!(out[..at] == data[..at] && out[at + len..] == data[at + len..], "缺口之外必须逐字节正确");
    }
}
