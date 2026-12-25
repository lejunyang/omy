//! 公钥访问的格式与业务回归；测试真实加解密，不以 mock 代替密钥匹配。
#![allow(clippy::indexing_slicing, clippy::cast_possible_truncation)]

use std::io::Cursor;
use std::path::{Path, PathBuf};
use omy_core::asymmetric::{self, PrivateKey, PublicKey};
use omy_core::crypto::{Argon2Params, CipherId, Fek, Kek, SecretKey};
use omy_core::file::{self, EncryptOptions, KeyAccess, RandomMaterial};
use omy_core::source::{MemorySource, read_source_range};
use omy_core::tlv::{TlvEntry, TlvSet, tlv_flags, types};

struct Temp(PathBuf);
impl Temp {
    fn new(name: &str) -> Self {
        let suffix: String = omy_core::util::random_16().iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("omy-public-{name}-{suffix}"));
        std::fs::create_dir_all(&dir).expect("创建独立测试目录");
        Self(dir)
    }
    fn join(&self, name: &str) -> PathBuf { self.0.join(name) }
}
impl Drop for Temp {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}
fn salt() -> [u8; 16] { core::array::from_fn(|i| (i as u8).wrapping_mul(13) ^ 0x79) }
fn data(n: usize) -> Vec<u8> { (0..n).map(|i| ((i % 251) as u8).wrapping_mul(17)).collect() }
fn kek() -> Kek { Kek::from_key(SecretKey::from_bytes(core::array::from_fn(|i| (i as u8).wrapping_mul(9) ^ 0x35))) }
fn opts(public_keys: Vec<PublicKey>) -> EncryptOptions {
    EncryptOptions { public_keys, filename: Some("测试.bin".into()), argon2: Argon2Params::TEST_WEAK, chunk_size: omy_core::header::MIN_CHUNK_SIZE, ..EncryptOptions::default() }
}
fn payload(bytes: &[u8]) -> &[u8] { &bytes[file::peek_header(bytes).expect("解析头部").header_len as usize..] }
fn join_header(head: Vec<u8>, original: &[u8]) -> Vec<u8> {
    let mut result = head;
    result.extend_from_slice(payload(original));
    result
}

#[test]
fn key_text_is_typed_checked_and_secret_debug_redacted() {
    let private = PrivateKey::generate();
    let public = private.public_key().expect("对应公钥");
    let text = private.to_text();
    assert_eq!(PrivateKey::from_text(&text).expect("导入私钥").public_key().expect("公钥"), public, "私钥备份若不能还原公钥，原文件将永远打不开");
    assert_eq!(PublicKey::from_text(&public.to_text()).expect("导入公钥"), public, "复制公钥必须保持相同身份");
    assert!(PrivateKey::from_text(&public.to_text()).is_err(), "不能把公开公钥误认为解密私钥");
    assert!(PublicKey::from_text(&text).is_err(), "粘贴私钥不能被当成可公开分享的公钥");
    let mut wrong = public.to_text().into_bytes();
    let i = wrong.len() - 4;
    wrong[i] = if wrong[i] == b'A' { b'B' } else { b'A' };
    assert!(PublicKey::from_text(std::str::from_utf8(&wrong).expect("文本")).is_err(), "抄错公钥必须在加密前被校验拦住");
    assert_eq!(format!("{private:?}"), "PrivateKey(<redacted>)", "私钥内容不能进入 Debug 日志");
    assert!(PublicKey::from_bytes([0u8; 32]).is_err(), "低阶公钥必须拒绝，不能封出永久打不开的入口");
    let mut alias = *public.as_bytes();
    alias[31] |= 128;
    assert!(PublicKey::from_bytes(alias).is_err(), "同一个点的非规范别名不能绕过去重");
}

#[test]
fn eight_public_keys_have_fixed_space_and_independent_symmetric_slots() {
    let private: Vec<PrivateKey> = (0..8).map(|_| PrivateKey::generate()).collect();
    let public: Vec<PublicKey> = private.iter().map(|k| k.public_key().expect("公钥")).collect();
    let plain = data(190_003);
    let passwords: Vec<Kek> = (0..8).map(|_| Kek::from_key(SecretKey::random())).collect();
    let old = file::encrypt(&plain, &passwords, &salt(), &opts(vec![]), &RandomMaterial::generate()).expect("密码加密");
    for count in [1, 2, 8] {
        let encrypted = file::encrypt(&plain, &passwords, &salt(), &opts(public[..count].to_vec()), &RandomMaterial::generate()).expect("公钥加密");
        assert_eq!(encrypted.header.header_len, old.header.header_len + 1024, "实际公钥数量不能影响固定预留空间");
        for (i, key) in private.iter().take(count).enumerate() {
            let opened = file::open_with_keys(&encrypted.bytes, &[], std::slice::from_ref(key)).expect("私钥打开");
            assert_eq!(opened.access, KeyAccess::PublicKey { key_index: 0, slot_index: i as u16 }, "公钥访问必须明确报告实际来源，不得冒充密码槽");
            assert_eq!(opened.kek_index, None, "私钥解锁不能返回不存在的 KEK 下标");
            assert_eq!(opened.public_keys().expect("授权清单"), public[..count], "管理清单与实际公钥入口必须一致");
            assert_eq!(opened.decrypt_all(&encrypted.bytes).expect("解密"), plain, "任何授权公钥都必须可还原完整内容");
        }
        for password in &passwords {
            assert!(file::open(&encrypted.bytes, std::slice::from_ref(password)).is_ok(), "新增八个公钥不能挤掉现有八个密码入口");
        }
        assert!(file::open_with_keys(&encrypted.bytes, &[], &[PrivateKey::generate()]).is_err(), "未授权私钥不能打开文件");
        for key in &public {
            assert!(!encrypted.bytes.windows(32).any(|w| w == key.as_bytes()), "长期公钥不能以明文暴露关联身份");
        }
    }
    let mut nine = public.clone();
    nine.push(PrivateKey::generate().public_key().expect("第九个公钥"));
    assert!(file::encrypt(b"x", &[], &salt(), &opts(nine), &RandomMaterial::generate()).is_err(), "第九个公钥不能被静默截断");
    assert!(file::encrypt(b"x", &[], &salt(), &opts(vec![public[0], public[0]]), &RandomMaterial::generate()).is_err(), "重复公钥不能浪费两个访问槽");
    assert!(file::encrypt(b"x", &[], &salt(), &opts(vec![]), &RandomMaterial::generate()).is_err(), "没有任何密钥入口必须拒绝，而不是产出不可恢复文件");
}

#[test]
fn public_only_streaming_keeps_random_reads_and_media_tlvs() {
    let private = PrivateKey::generate();
    let public = private.public_key().expect("公钥");
    let plain = data(210_013);
    for cipher in [CipherId::ChaCha20Poly1305, CipherId::Aes256Gcm] {
        for compress in [false, true] {
            let options = EncryptOptions { cipher, compress, thumbnail: Some(b"thumbnail".to_vec()), media_meta: Some(b"media".to_vec()), moov_cache: Some(b"moov".to_vec()), ..opts(vec![public]) };
            let mut output = Cursor::new(Vec::new());
            let streamed = file::encrypt_stream(&mut Cursor::new(&plain), plain.len() as u64, &[], &salt(), &options, &RandomMaterial::generate(), &mut output, None, None).expect("流式公钥加密");
            let bytes = output.into_inner();
            let opened = file::open_with_keys(&streamed.head, &[], std::slice::from_ref(&private)).expect("只读头私钥打开");
            let source = MemorySource::new(&bytes).expect("块来源");
            for (offset, len) in [(0, 31), (65_521, 100), (200_000, 3_000)] {
                assert_eq!(read_source_range(&source, &opened, offset, len).expect("随机读取"), plain[offset as usize..(offset + len) as usize], "跨块 seek 必须仍由统一来源正确解密，不能只支持整份读取");
            }
            assert_eq!(opened.thumbnail().expect("缩略图"), b"thumbnail", "公钥解锁也必须能预览加密缩略图");
            assert_eq!(opened.moov_cache().expect("moov"), b"moov", "公钥文件不能丢起播元数据");
            assert_eq!(opened.decrypt_all(&bytes).expect("完整解密"), plain, "流式占位和最终头长度必须一致");
        }
    }
}

#[test]
fn tampering_and_duplicate_extension_never_become_authenticated_metadata() {
    let private = PrivateKey::generate();
    let encrypted = file::encrypt(b"secret", &[kek()], &salt(), &opts(vec![private.public_key().expect("公钥")]), &RandomMaterial::generate()).expect("加密");
    let opened = file::open(&encrypted.bytes, &[kek()]).expect("密码打开");
    let mut bad = encrypted.bytes.clone();
    bad[80] ^= 1;
    assert!(matches!(file::open_with_keys(&bad, &[], std::slice::from_ref(&private)), Err(omy_core::Error::HeaderMacMismatch)), "解封成功不代表头部可信，篡改明文参数必须被 MAC 拦住；实际结果 {:?}", file::open_with_keys(&bad, &[], std::slice::from_ref(&private)));
    let mut duplicate = opened.tlvs.clone();
    duplicate.push(opened.tlvs.find(types::KEY_ACCESS).expect("扩展").clone());
    let mut header = opened.header.clone();
    let blob = duplicate.to_bytes();
    header.tlv_len = blob.len() as u32;
    header.header_len = (omy_core::header::TLV_AREA_OFFSET + blob.len() + 32) as u32;
    let mut bad = header.to_bytes().expect("头编码").to_vec();
    bad.extend_from_slice(&encrypted.bytes[omy_core::header::SLOT_AREA_OFFSET..omy_core::header::TLV_AREA_OFFSET]);
    bad.extend_from_slice(&blob);
    let mac = omy_core::crypto::header_mac(&opened.fek().derive_header_mac_key(&header.file_uuid), &bad);
    bad.extend_from_slice(&mac);
    assert!(file::open(&bad, &[kek()]).is_err(), "即使 MAC 正确，重复访问区也必须拒绝，否则读写可能选不同授权");
    let mut unknown = TlvSet::new();
    unknown.push(TlvEntry::new(0x1234, tlv_flags::CRITICAL, vec![]));
    assert!(unknown.check_critical().is_err(), "旧客户端靠 CRITICAL 拒绝新访问区，不能退为忽略");
}

#[test]
fn public_access_rewrite_grows_once_preserves_payload_and_revokes_current_copy() {
    let first = PrivateKey::generate();
    let second = PrivateKey::generate();
    let first_public = first.public_key().expect("公钥一");
    let second_public = second.public_key().expect("公钥二");
    let old = file::encrypt(&data(160_000), &[kek()], &salt(), &opts(vec![]), &RandomMaterial::generate()).expect("旧文件");
    let enabled = join_header(file::rewrite_key_access_header(&old.bytes, &[kek()], &[], &[first_public]).expect("首次启用"), &old.bytes);
    assert_eq!(enabled.len(), old.bytes.len() + 1024, "旧文件没有空位，首次启用必须真实增长 1 KiB");
    assert_eq!(payload(&enabled), payload(&old.bytes), "启用公钥只搬密文，不应重新加密载荷");
    let changed = join_header(file::rewrite_key_access_header(&enabled, &[], std::slice::from_ref(&first), &[second_public]).expect("替换授权"), &enabled);
    assert_eq!(changed.len(), enabled.len(), "后续更换公钥必须在预留区内定长完成");
    assert!(file::open_with_keys(&changed, &[], std::slice::from_ref(&first)).is_err(), "移除的私钥不能打开当前副本");
    assert!(file::open_with_keys(&changed, &[], std::slice::from_ref(&second)).is_ok(), "新增的私钥必须实际得到访问权");
    assert!(file::open_with_keys(&enabled, &[], std::slice::from_ref(&first)).is_ok(), "撤销无法回收旧副本，测试不能宣称能收回它");
    let removed = join_header(file::rewrite_key_access_header(&changed, &[kek()], &[], &[]).expect("保留密码后移除全部公钥"), &changed);
    assert_eq!(removed.len(), changed.len(), "全部移除后仍保留已启用空间，不能重新移动载荷");
    assert!(file::open_with_keys(&removed, &[], std::slice::from_ref(&second)).is_err(), "公钥清单为空时实际封装也必须作废");
    let only = file::encrypt(b"x", &[], &salt(), &opts(vec![first_public]), &RandomMaterial::generate()).expect("仅公钥");
    assert!(file::rewrite_key_access_header(&only.bytes, &[], std::slice::from_ref(&first), &[]).is_err(), "不能删除纯公钥文件最后一个入口");
    let temp = Temp::new("rewrite");
    let path = temp.join("file.omy");
    std::fs::write(&path, &old.bytes).expect("写入旧文件");
    file::rewrite_key_access_file(&path, &[kek()], &[], &[first_public]).expect("原子流式改写");
    let bytes = std::fs::read(&path).expect("读取新文件");
    assert!(file::open_with_keys(&bytes, &[], &[first]).is_ok(), "磁盘改写必须提交真实公钥访问头部");
    assert_eq!(payload(&bytes), payload(&old.bytes), "磁盘搬运不能丢失或截断密文载荷");
}

#[test]
fn password_rewrite_external_edit_and_fek_rotation_preserve_public_access() {
    let private = PrivateKey::generate();
    let public = private.public_key().expect("公钥");
    let old = file::encrypt(b"before", &[kek()], &salt(), &opts(vec![public]), &RandomMaterial::generate()).expect("混合加密");
    let next = Kek::from_key(SecretKey::random());
    let rewrite = omy_core::keyslot::rewrite_slots(&old.bytes, &[kek()], std::slice::from_ref(&next), omy_core::keyslot::OtherSlots::Discard).expect("改密码");
    assert_eq!(file::open_with_keys(&rewrite.bytes, &[], std::slice::from_ref(&private)).expect("私钥仍有效").decrypt_all(&rewrite.bytes).expect("解密"), b"before", "密码清场不能清掉独立公钥授权");
    let mut nonce = [0u8; 7];
    omy_core::util::fill_random(&mut nonce);
    let edited = omy_core::reencrypt::replace_plaintext_preserving_slots_with_keys(&rewrite.bytes, &[], std::slice::from_ref(&private), b"after external edit", &omy_core::reencrypt::ReplacementMetadata::default(), nonce).expect("私钥外部编辑");
    assert!(file::open(&edited.bytes, std::slice::from_ref(&next)).is_ok(), "私钥编辑不能丢掉未知密码和恢复入口");
    assert_eq!(file::open_with_keys(&edited.bytes, &[], std::slice::from_ref(&private)).expect("私钥打开").decrypt_all(&edited.bytes).expect("编辑内容"), b"after external edit", "回写必须使用新内容而不丢授权");
    let rotated = omy_core::reencrypt::rotate_fek_with_keys_and_progress(&edited.bytes, &[], std::slice::from_ref(&private), &[], None, &RandomMaterial::generate(), None, None).expect("私钥轮换");
    let new_opened = file::open_with_keys(&rotated.bytes, &[], std::slice::from_ref(&private)).expect("轮换私钥访问");
    assert_eq!(new_opened.decrypt_all(&rotated.bytes).expect("轮换内容"), b"after external edit", "公钥入口必须封装新 FEK 而不是继续封旧 FEK");
    assert_ne!(new_opened.fek().as_key().as_bytes(), file::open_with_keys(&edited.bytes, &[], std::slice::from_ref(&private)).expect("旧 FEK").fek().as_key().as_bytes(), "轮换必须真的更换 FEK");
    assert!(file::open(&rotated.bytes, std::slice::from_ref(&next)).is_err(), "没有保留的旧密码必须失效，不能搬旧槽");
}

#[test]
fn session_private_keys_are_cross_vault_and_lockable_without_eight_key_limit() {
    let mut session = omy_core::session::SessionKeys::new().with_idle_timeout(std::time::Duration::ZERO);
    let mut pairs = Vec::new();
    for _ in 0..10 {
        let private = PrivateKey::generate();
        pairs.push(private.public_key().expect("公钥"));
        assert!(session.add_private_key("同名", private).expect("装入"), "重名不能覆盖不同密钥对，应用总数不受八个入口限制");
    }
    assert_eq!(session.len(), 10, "私钥必须计入会话数量和锁定状态");
    assert!(!session.is_empty(), "只有私钥的会话不能被误当已锁定");
    for vault_salt in [salt(), omy_core::util::random_16()] {
        let file = file::encrypt(b"session", &[], &vault_salt, &opts(vec![pairs[9]]), &RandomMaterial::generate()).expect("跨库文件");
        assert!(session.open_file(&file.bytes).is_ok(), "私钥不按库盐派生，必须跨库复用");
    }
    assert!(session.all_keks().is_empty(), "私钥不能冒充 KEK 进入位置密码槽");
    assert!(session.auto_lock_if_idle(), "纯私钥会话也必须触发自动锁定");
    assert!(session.private_keys().is_empty(), "锁定必须实际删除并清零私钥，不能只清密码池");
}

fn tree_fixture(temp: &Temp) -> PathBuf {
    let src = temp.join("资料");
    std::fs::create_dir_all(src.join("子目录")).expect("子目录");
    std::fs::create_dir_all(src.join("空目录")).expect("空目录");
    std::fs::write(src.join("甲.txt"), b"alpha").expect("甲");
    std::fs::write(src.join("子目录").join("乙.bin"), data(90_017)).expect("乙");
    src
}
fn encrypted_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root).expect("遍历") {
        let path = entry.expect("条目").path();
        if path.is_dir() { files.extend(encrypted_files(&path)); }
        else if path.extension().is_some_and(|e| e == "omy") { files.push(path); }
    }
    files
}

#[test]
fn public_tree_opens_names_files_empty_dirs_and_standalone_subtrees() {
    let temp = Temp::new("tree");
    let src = tree_fixture(&temp);
    let private = PrivateKey::generate();
    let public = private.public_key().expect("公钥");
    let encrypted = omy_core::tree::encrypt_tree(&src, &temp.join("encrypted"), &[], &salt(), &opts(vec![public]), None).expect("仅公钥树加密");
    let decrypted = omy_core::tree::decrypt_tree_with_keys(&encrypted.root, &temp.join("decrypted"), &[], std::slice::from_ref(&private), &[0u8; 16], CipherId::Aes256Gcm, None).expect("树私钥解密");
    assert_eq!(std::fs::read(decrypted.root.join("甲.txt")).expect("甲"), b"alpha", "目录名与正文都必须由同一私钥正确还原");
    assert_eq!(std::fs::read(decrypted.root.join("子目录").join("乙.bin")).expect("乙"), data(90_017), "树的深层文件必须覆盖公钥加密");
    assert!(decrypted.root.join("空目录").is_dir(), "没有文件的目录也必须能通过边车解开名字");
    let blob = std::fs::read(encrypted.root.join(omy_core::dirsidecar::KEYS_SIDECAR)).expect("边车");
    assert_eq!(blob.len(), omy_core::dirsidecar::SIDECAR_LEN + 48 + 1024 + 32, "v2 边车固定预留 1 KiB 访问区，并独立带参数和 MAC");
    assert!(omy_core::dirsidecar::open_sidecar(&blob, &[], &salt(), CipherId::ChaCha20Poly1305).is_err(), "没有私钥或密码不能凭明文参数获得 DK");
    let (dk, _) = omy_core::dirsidecar::open_sidecar_with_keys(&blob, &[], std::slice::from_ref(&private), &salt(), CipherId::ChaCha20Poly1305).expect("目录 DK");
    assert_eq!(omy_core::dirsidecar::sidecar_public_keys(&blob, &dk).expect("目录公钥"), vec![public], "目录授权清单不能漏掉公钥");
    for entry in std::fs::read_dir(&encrypted.root).expect("子目录") {
        let child = entry.expect("条目").path();
        if child.is_dir() {
            assert!(omy_core::tree::decrypt_tree_with_keys(&child, &temp.join("standalone"), &[], std::slice::from_ref(&private), &salt(), CipherId::ChaCha20Poly1305, None).is_ok(), "任何子目录单独分享也必须自包含公钥授权");
        }
    }
    let mut session = omy_core::session::SessionKeys::new();
    session.add_private_key("我的私钥", private).expect("装入私钥");
    let scan = omy_core::scan::scan_dir(&encrypted.root, &session, &omy_core::scan::ScanOptions::omy_only()).expect("扫描");
    assert_eq!(scan.stats.unlocked, 2, "私钥扫描必须命中全部树文件，而不只解目录名");
    let file = encrypted_files(&encrypted.root).remove(0);
    let mut bad = std::fs::read(&file).expect("文件");
    bad[80] ^= 1;
    std::fs::write(&file, &bad).expect("篡改测试文件");
    assert!(matches!(omy_core::scan::probe_file(&file, &session), Err(omy_core::Error::HeaderMacMismatch)), "扫描也必须拒绝篡改头，不能仅解封即报告成功；实际结果 {:?}", omy_core::scan::probe_file(&file, &session));
}

#[test]
fn public_empty_tree_and_tree_rekey_preserve_directory_access() {
    let temp = Temp::new("empty-rekey");
    let empty = temp.join("全空目录");
    std::fs::create_dir_all(&empty).expect("空目录");
    let private = PrivateKey::generate();
    let options = opts(vec![private.public_key().expect("公钥")]);
    let encrypted = omy_core::tree::encrypt_tree(&empty, &temp.join("empty-encrypted"), &[], &salt(), &options, None).expect("空树加密");
    assert!(omy_core::tree::find_any_file(&encrypted.root).is_none(), "测试必须没有样本文件，否则证明不了空树自描述解锁");
    assert!(omy_core::tree::decrypt_tree_with_keys(&encrypted.root, &temp.join("empty-opened"), &[], std::slice::from_ref(&private), &salt(), CipherId::ChaCha20Poly1305, None).is_ok(), "仅公钥空树也必须能打开目录名");
    let src = tree_fixture(&temp);
    let encrypted = omy_core::tree::encrypt_tree(&src, &temp.join("mixed-encrypted"), &[kek()], &salt(), &options, None).expect("混合树加密");
    let next = Kek::from_key(SecretKey::random());
    for others in [omy_core::keyslot::OtherSlots::Carry, omy_core::keyslot::OtherSlots::Discard] {
        let report = omy_core::tree::rekey_tree(&encrypted.root, &[kek(), next.duplicate()], std::slice::from_ref(&next), &salt(), options.cipher, others).expect("树改密码");
        assert!(report.is_complete(), "密码改写不能因新版边车丢失未知授权：{:?}", report.failed);
        assert!(omy_core::tree::decrypt_tree_with_keys(&encrypted.root, &temp.join(if others == omy_core::keyslot::OtherSlots::Carry { "carry-open" } else { "discard-open" }), &[], std::slice::from_ref(&private), &salt(), options.cipher, None).is_ok(), "两种密码策略都必须保留目录和每文件的独立公钥访问");
    }
    let replacement = PrivateKey::generate();
    let report = omy_core::tree::rewrite_tree_public_keys(&encrypted.root, &[], std::slice::from_ref(&private), &[replacement.public_key().expect("新公钥")], &salt(), options.cipher, options.argon2).expect("整树替换公钥");
    assert!(report.is_complete(), "树授权必须改完每个目录边车与文件：{:?}", report.failed);
    assert_eq!(report.changed, 2, "不能只改目录 DK 而漏掉文件 FEK");
    assert!(omy_core::tree::decrypt_tree_with_keys(&encrypted.root, &temp.join("old-denied"), &[], std::slice::from_ref(&private), &salt(), options.cipher, None).is_err(), "旧公钥被移除后根目录也必须拒绝");
    assert!(omy_core::tree::decrypt_tree_with_keys(&encrypted.root, &temp.join("new-allowed"), &[], &[replacement], &salt(), options.cipher, None).is_ok(), "替换公钥必须同步覆盖目录名与文件正文");
}

#[test]
fn public_streamed_container_extracts_all_files_and_empty_directories() {
    let temp = Temp::new("container");
    let src = tree_fixture(&temp);
    let private = PrivateKey::generate();
    let plan = omy_core::pack::plan_folder(&src).expect("流式目录计划");
    let options = EncryptOptions { folder_index: Some(plan.placeholder_index().expect("索引占位")), ..opts(vec![private.public_key().expect("公钥")]) };
    let mut reader = plan.reader();
    let hashes = reader.hashes();
    let mut output = Cursor::new(Vec::new());
    file::encrypt_stream(&mut reader, plan.total_size, &[], &salt(), &options, &RandomMaterial::generate(), &mut output, None, Some(&mut || Ok(plan.finish(&hashes.borrow())?.encode()))).expect("仅公钥流式容器");
    let bytes = output.into_inner();
    let opened = file::open_with_keys(&bytes, &[], &[private]).expect("私钥开包");
    let source = MemorySource::new(&bytes).expect("块来源");
    let report = omy_core::unpack::extract_container_with(&opened.folder_index().expect("解密索引"), &mut |offset, len| read_source_range(&source, &opened, offset, len), &temp.join("unpacked")).expect("随机读取解包");
    assert_eq!(report.files, 2, "目录包的所有文件必须受同一公钥授权控制");
    assert_eq!(std::fs::read(report.root.join("甲.txt")).expect("甲"), b"alpha", "目录包路径与内容不能张冠李戴");
    assert!(report.root.join("空目录").is_dir(), "加密索引中的空目录不能在解包时丢失");
}

#[test]
fn sidecar_tampering_is_rejected_for_password_and_private_open() {
    let private = PrivateKey::generate();
    let dk = omy_core::dirsidecar::DirKey::generate();
    let nonce: [u8; 12] = core::array::from_fn(|i| i as u8);
    let blob = omy_core::dirsidecar::build_sidecar_with_public_keys(&[kek()], &dk, &salt(), &nonce, CipherId::ChaCha20Poly1305, Argon2Params::TEST_WEAK, None, &[private.public_key().expect("公钥")]).expect("v2 边车");
    let mut bad = blob.clone();
    bad[30] ^= 1;
    assert!(matches!(omy_core::dirsidecar::open_sidecar_with_keys(&bad, &[], std::slice::from_ref(&private), &salt(), CipherId::ChaCha20Poly1305), Err(omy_core::Error::HeaderMacMismatch)), "私钥解封 DK 后还必须验证包含密码槽的整个边车");
    let mut bad = blob.clone();
    let last = bad.len() - 33;
    bad[last] ^= 1;
    assert!(matches!(omy_core::dirsidecar::open_sidecar(&bad, &[kek()], &salt(), CipherId::ChaCha20Poly1305), Err(omy_core::Error::HeaderMacMismatch)), "密码解开新版边车也必须验证公钥扩展，不能绕过 MAC");
    assert!(omy_core::dirsidecar::public_sidecar_params(&blob[..blob.len() - 1]).is_err(), "截断边车必须在有界结构解析中拒绝");
    let empty = asymmetric::seal_access(&[], &Fek::random().as_key().duplicate(), &salt()).expect("保留区");
    assert_eq!(empty.len(), asymmetric::ACCESS_VALUE_LEN, "已启用但空公钥清单仍固定占用空间");
}

#[test]
fn public_access_and_slot_rules_hold_together() {
    // 公钥入口与「改密码只动命中的那个槽」是分头加进来的两套改写逻辑。
    // 只要有一处按旧边车长度判断，带公钥的树改一次密码就会重建边车，
    // 恢复码或公钥其中一个静默失效。
    use omy_core::keyslot::OtherSlots;
    use omy_core::slotdir::{SlotDirectory, SlotEntry, SlotKind};
    let temp = Temp::new("slot-rules");
    let src = tree_fixture(&temp);
    let private = PrivateKey::generate();
    let [owner, reco, mate, next] = [(); 4].map(|()| Kek::from_key(SecretKey::random()));
    let mut dir = SlotDirectory::new();
    for (i, kind) in [SlotKind::Vault, SlotKind::Recovery, SlotKind::Vault].into_iter().enumerate() {
        dir.set(i, SlotEntry::of(kind)).expect("槽位");
    }
    let options = EncryptOptions { slot_directory: Some(dir.encode()), ..opts(vec![private.public_key().expect("公钥")]) };
    let keks = [owner.duplicate(), reco.duplicate(), mate.duplicate()];
    let root = omy_core::tree::encrypt_tree(&src, &temp.join("enc"), &keks, &salt(), &options, None).expect("加密").root;
    let opens = |name: &str, keks: &[Kek], private: &[PrivateKey]| {
        omy_core::tree::decrypt_tree_with_keys(&root, &temp.join(name), keks, private, &salt(), options.cipher, None).is_ok()
    };

    let rep = omy_core::tree::rekey_tree(&root, &[mate.duplicate()], &[next.duplicate()], &salt(), options.cipher, OtherSlots::Carry).expect("用第二个密码改密码");
    assert!(rep.is_complete(), "{:?}", rep.failed);
    assert!(opens("next", &[next.duplicate()], &[]), "新密码必须能打开");
    assert!(opens("owner", &[owner.duplicate()], &[]), "没动过的主密码必须仍能打开");
    assert!(opens("reco", &[reco.duplicate()], &[]), "恢复码必须仍能打开目录名和文件");
    assert!(opens("private", &[], std::slice::from_ref(&private)), "公钥授权与密码改写无关");
    assert!(!opens("mate", &[mate], &[]), "被换掉的密码必须真的失效");

    let rep = omy_core::tree::tree_remove_slot(&root, &[owner.duplicate()], 2, &salt(), options.cipher).expect("删除密码");
    assert!(rep.is_complete(), "{:?}", rep.failed);
    assert!(!opens("removed", &[next], &[]), "删除后的密码不能再打开");
    assert!(opens("private-after", &[], std::slice::from_ref(&private)), "删除密码不能连带丢掉公钥授权");
    assert!(opens("reco-after", &[reco], &[]), "删除别人的密码不能动恢复码");
}

#[test]
fn private_key_can_add_passwords_without_touching_managed_slots() {
    // 用私钥打开时命中的是公钥访问槽，它的下标与密码槽无关。当成密码槽用的话，
    // 会把占着同一下标的密码当成「当前密码」清掉。
    use omy_core::keyslot::{OtherSlots, rewrite_slots_with_keys};
    use omy_core::slotdir::{SlotDirectory, SlotEntry, SlotKind};
    let private = PrivateKey::generate();
    let owner = kek();
    let next = Kek::from_key(SecretKey::random());
    let mut dir = SlotDirectory::new();
    dir.set(0, SlotEntry::of(SlotKind::Vault)).expect("槽位");
    let options = EncryptOptions { slot_directory: Some(dir.encode()), ..opts(vec![private.public_key().expect("公钥")]) };
    let bytes = file::encrypt(&data(4096), &[owner.duplicate()], &salt(), &options, &RandomMaterial::generate()).expect("加密").bytes;
    let out = rewrite_slots_with_keys(&bytes, &[], std::slice::from_ref(&private), &[next.duplicate()], OtherSlots::Carry).expect("用私钥添加密码");
    for k in [&owner, &next] {
        assert!(file::open(&out.bytes, &[k.duplicate()]).is_ok(), "原密码与新密码都必须能打开");
    }
    let listed = file::open(&out.bytes, &[next]).expect("打开").slot_directory().expect("清单");
    assert_eq!(listed.get(1).map(|e| e.kind), Some(SlotKind::Vault), "槽位清单必须如实多出一个密码");

    // 可否认模式下从私钥进来没有「当前槽」，八个密码也得放得下
    let bytes = file::encrypt(&data(4096), &[], &salt(), &opts(vec![private.public_key().expect("公钥")]), &RandomMaterial::generate()).expect("仅公钥加密").bytes;
    let eight: Vec<Kek> = (0..8).map(|_| Kek::from_key(SecretKey::random())).collect();
    let out = rewrite_slots_with_keys(&bytes, &[], &[private], &eight, OtherSlots::Carry).expect("八个密码");
    assert!(eight.iter().all(|k| file::open(&out.bytes, &[k.duplicate()]).is_ok()), "每个密码都必须能打开");
}
