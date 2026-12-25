//! 树形目录的槽位可管理模式。
//!
//! 与单文件的分工：`slot_managed.rs` 验的是文件头里的槽位目录，
//! 这个验的是边车（`.omy-keys`）里的。两者格式不同——边车的包裹密钥
//! 与槽位下标无关，而文件的绑定 `slot_index`。

use omy_core::crypto::{Argon2Params, CipherId, Kek};
use omy_core::slotdir::{SlotEntry, SlotKind};
use omy_core::file::EncryptOptions;
use omy_core::keyslot::OtherSlots;
use omy_core::tree::encrypt_tree;
use std::path::{Path, PathBuf};

const SALT: [u8; 16] = [7u8; 16];

fn kek(pw: &str) -> Kek {
    Kek::from_password(pw.as_bytes(), &SALT, Argon2Params::TEST_WEAK).expect("派生 KEK")
}

fn tmp(name: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("omy-tree-managed-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).expect("建临时目录");
    p
}

/// 造一棵两层的小树。
fn make_src(root: &std::path::Path) {
    std::fs::create_dir_all(root.join("子目录")).expect("建子目录");
    std::fs::write(root.join("甲.txt"), b"alpha").expect("写甲");
    std::fs::write(root.join("子目录").join("乙.txt"), b"beta").expect("写乙");
}

fn managed_dir(kinds: &[SlotKind]) -> Vec<u8> {
    let mut d = omy_core::slotdir::SlotDirectory::new();
    for (i, k) in kinds.iter().enumerate() {
        d.set(i, SlotEntry::of(*k)).expect("set");
    }
    d.encode()
}

fn opts(slot_dir: Option<Vec<u8>>) -> EncryptOptions {
    EncryptOptions {
        argon2: Argon2Params::TEST_WEAK,
        slot_directory: slot_dir,
        ..EncryptOptions::default()
    }
}

#[test]
fn tree_managed_mode_lists_slot_kinds() {
    // 最基础的一条：加密时选可管理模式，之后能列出每个槽是什么。
    //
    // 不这样会怎样：树形一直只能显示「查不出来」，而同一个界面上
    // 单文件能列出清单——同一个功能在两种对象上表现不一致。
    let work = tmp("list");
    let src = work.join("机密项目");
    make_src(&src);
    let out = work.join("out");
    std::fs::create_dir_all(&out).expect("建输出目录");

    let owner = kek("owner");
    let mate = kek("mate");
    let dir = managed_dir(&[SlotKind::Vault, SlotKind::Vault]);
    encrypt_tree(
        &src,
        &out,
        &[owner.duplicate(), mate.duplicate()],
        &SALT,
        &opts(Some(dir)), None)
    .expect("加密");

    let enc_root = std::fs::read_dir(&out)
        .expect("读输出")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("应当有一个密文根目录");

    let info = omy_core::tree::tree_slots(
        &enc_root,
        &[owner.duplicate()],
        &SALT,
        CipherId::ChaCha20Poly1305,
    )
    .expect("读槽位");

    assert!(info.managed, "应当是可管理模式");
    let d = info.directory.expect("应当有目录");
    assert_eq!(d.used(), 2, "两把钥匙");
    assert_eq!(info.current, 0, "owner 在 slot 0");

    // 换一把钥匙读，current 要跟着变——精确删除依赖这个下标，
    // 它错了就会删到别人头上
    let info2 = omy_core::tree::tree_slots(&enc_root, &[mate], &SALT, CipherId::ChaCha20Poly1305)
        .expect("读槽位");
    assert_eq!(info2.current, 1, "mate 在 slot 1");

    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn tree_deniable_mode_reports_no_directory() {
    // 反证：可否认模式必须如实说「没有目录」，而不是返回空目录。
    let work = tmp("deniable");
    let src = work.join("普通");
    make_src(&src);
    let out = work.join("out");
    std::fs::create_dir_all(&out).expect("建输出目录");

    let owner = kek("owner");
    encrypt_tree(&src, &out, &[owner.duplicate()], &SALT, &opts(None), None).expect("加密");

    let enc_root = std::fs::read_dir(&out)
        .expect("读输出")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("密文根目录");

    let info = omy_core::tree::tree_slots(&enc_root, &[owner], &SALT, CipherId::ChaCha20Poly1305)
        .expect("读槽位");
    assert!(!info.managed);
    assert!(info.directory.is_none(), "可否认模式不该给出目录");

    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn tree_precise_removal_keeps_the_others() {
    // 树形可管理模式存在的理由：精确踢掉一个协作者而保住恢复码。
    let work = tmp("remove");
    let src = work.join("项目");
    make_src(&src);
    let out = work.join("out");
    std::fs::create_dir_all(&out).expect("建输出目录");

    let owner = kek("owner");
    let mate = kek("mate");
    let reco = kek("reco");
    let dir = managed_dir(&[SlotKind::Vault, SlotKind::Vault, SlotKind::Recovery]);
    encrypt_tree(
        &src,
        &out,
        &[owner.duplicate(), mate.duplicate(), reco.duplicate()],
        &SALT,
        &opts(Some(dir)), None)
    .expect("加密");

    let enc_root = std::fs::read_dir(&out)
        .expect("读输出")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("密文根目录");

    // 前提自证：三把钥匙一开始都能解开这棵树
    for (name, k) in [("owner", &owner), ("mate", &mate), ("reco", &reco)] {
        assert!(
            omy_core::tree::tree_slots(&enc_root, &[k.duplicate()], &SALT, CipherId::ChaCha20Poly1305)
                .is_ok(),
            "{name} 一开始就该能解开"
        );
    }

    let rep = omy_core::tree::tree_remove_slot(
        &enc_root,
        &[owner.duplicate()],
        1,
        &SALT,
        CipherId::ChaCha20Poly1305,
    )
    .expect("删除 slot 1");
    assert!(rep.is_complete(), "{:?}", rep.failed);
    assert_eq!(rep.changed, 2, "两个文件都要改");
    // 不这样会怎样：只清边车的话，对方看不到文件夹名字，却仍能用原来的密码
    // 打开里面每一个文件——用户以为撤销了访问权，实际没有
    assert_eq!(opens_everything(&enc_root, &mate), (false, false), "一处都不能剩");
    assert_eq!(opens_everything(&enc_root, &owner), (true, true));
    assert_eq!(opens_everything(&enc_root, &reco), (true, true));

    assert!(
        omy_core::tree::tree_slots(&enc_root, &[owner.duplicate()], &SALT, CipherId::ChaCha20Poly1305)
            .is_ok(),
        "主密码不该受影响"
    );
    assert!(
        omy_core::tree::tree_slots(&enc_root, &[reco], &SALT, CipherId::ChaCha20Poly1305).is_ok(),
        "恢复码必须保住——这正是可管理模式的全部意义"
    );
    assert!(
        omy_core::tree::tree_slots(&enc_root, &[mate.duplicate()], &SALT, CipherId::ChaCha20Poly1305)
            .is_err(),
        "被踢掉的协作者必须再也解不开"
    );

    // 目录要同步更新，否则下次读会以为 slot 1 还有人
    let after =
        omy_core::tree::tree_slots(&enc_root, &[owner], &SALT, CipherId::ChaCha20Poly1305)
            .expect("读槽位");
    let d = after.directory.expect("目录");
    assert_eq!(d.get(1).expect("slot 1").kind, SlotKind::Empty);
    assert_eq!(d.get(2).expect("slot 2").kind, SlotKind::Recovery);
    assert_eq!(d.used(), 2);

    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn removal_reaches_every_subdirectory() {
    // 漏改任何一个子目录，那个子目录被单独拷走时被删的钥匙仍能解开
    // 它的名字——「删掉了」就只在根目录成立。
    let work = tmp("deep");
    let src = work.join("深");
    std::fs::create_dir_all(src.join("一").join("二")).expect("建深层目录");
    std::fs::write(src.join("一").join("二").join("丙.txt"), b"gamma").expect("写丙");
    let out = work.join("out");
    std::fs::create_dir_all(&out).expect("建输出目录");

    let owner = kek("owner");
    let mate = kek("mate");
    let dir = managed_dir(&[SlotKind::Vault, SlotKind::Vault]);
    encrypt_tree(
        &src,
        &out,
        &[owner.duplicate(), mate.duplicate()],
        &SALT,
        &opts(Some(dir)), None)
    .expect("加密");

    let enc_root = std::fs::read_dir(&out)
        .expect("读输出")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("密文根目录");

    omy_core::tree::tree_remove_slot(
        &enc_root,
        &[owner.duplicate()],
        1,
        &SALT,
        CipherId::ChaCha20Poly1305,
    )
    .expect("删除");

    // 逐个子目录核对：每一份边车都不该再被 mate 解开
    let mut stack = vec![enc_root];
    let mut checked = 0usize;
    while let Some(cur) = stack.pop() {
        if cur.join(".omy-keys").exists() {
            checked += 1;
            assert!(
                omy_core::tree::tree_slots(&cur, &[mate.duplicate()], &SALT, CipherId::ChaCha20Poly1305)
                    .is_err(),
                "{} 的边车还能被已删除的钥匙解开",
                cur.display()
            );
        }
        let Ok(rd) = std::fs::read_dir(&cur) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            }
        }
    }
    assert!(checked >= 3, "深层树至少该有 3 份边车，实际检查了 {checked} 份");

    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn refuses_to_remove_the_key_in_use() {
    // 删掉自己正在用的那把，之后就没法继续操作了。必须拦住。
    let work = tmp("self");
    let src = work.join("自");
    make_src(&src);
    let out = work.join("out");
    std::fs::create_dir_all(&out).expect("建输出目录");

    let owner = kek("owner");
    let mate = kek("mate");
    let dir = managed_dir(&[SlotKind::Vault, SlotKind::Vault]);
    encrypt_tree(
        &src,
        &out,
        &[owner.duplicate(), mate],
        &SALT,
        &opts(Some(dir)), None)
    .expect("加密");

    let enc_root = std::fs::read_dir(&out)
        .expect("读输出")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("密文根目录");

    assert!(
        omy_core::tree::tree_remove_slot(&enc_root, &[owner], 0, &SALT, CipherId::ChaCha20Poly1305)
            .is_err(),
        "删掉当前这把钥匙必须被拒绝"
    );

    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn deniable_tree_rejects_precise_removal() {
    // 可否认模式下分不清哪个槽是谁，精确删除无从谈起。要明确报错，
    // 而不是删错一个人。
    let work = tmp("den-rm");
    let src = work.join("普通");
    make_src(&src);
    let out = work.join("out");
    std::fs::create_dir_all(&out).expect("建输出目录");

    let owner = kek("owner");
    let mate = kek("mate");
    encrypt_tree(&src, &out, &[owner.duplicate(), mate], &SALT, &opts(None), None).expect("加密");

    let enc_root = std::fs::read_dir(&out)
        .expect("读输出")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("密文根目录");

    assert!(
        omy_core::tree::tree_remove_slot(&enc_root, &[owner], 1, &SALT, CipherId::ChaCha20Poly1305)
            .is_err(),
        "可否认模式应当拒绝精确删除"
    );

    let _ = std::fs::remove_dir_all(&work);
}
#[test]
fn rekey_keeps_the_tree_manageable() {
    // 换密码不该让整棵树静默退回可否认模式。
    //
    // 不这样会怎样：用户只是改了个密码，下次想精确删协作者时发现
    // 「能看清有几把钥匙」这个能力没了，而当初加密时他是特意选的。
    // 单文件的 reencrypt 犯过同样的错。
    //
    // 这条断言原先只在 CLI 脚本里有，core 层没覆盖——变异测试把这个
    // 缺口抓了出来。
    let work = tmp("rekey");
    let src = work.join("换密码");
    make_src(&src);
    let out = work.join("out");
    std::fs::create_dir_all(&out).expect("建输出目录");

    let owner = kek("owner");
    let dir = managed_dir(&[SlotKind::Vault]);
    encrypt_tree(&src, &out, &[owner.duplicate()], &SALT, &opts(Some(dir)), None).expect("加密");

    let enc_root = std::fs::read_dir(&out)
        .expect("读输出")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("密文根目录");

    // 前提自证：换之前确实是可管理模式
    let before =
        omy_core::tree::tree_slots(&enc_root, &[owner.duplicate()], &SALT, CipherId::ChaCha20Poly1305)
            .expect("读槽位");
    assert!(before.managed, "加密时就该是可管理模式");

    let fresh = kek("fresh");
    omy_core::tree::rekey_tree(
        &enc_root,
        &[owner],
        &[fresh.duplicate()],
        &SALT,
        CipherId::ChaCha20Poly1305,
        omy_core::keyslot::OtherSlots::Carry,
    )
    .expect("换密码");

    let after = omy_core::tree::tree_slots(&enc_root, &[fresh], &SALT, CipherId::ChaCha20Poly1305)
        .expect("换完之后应当还能读槽位");
    assert!(after.managed, "换密码后退回可否认模式了");
    assert_eq!(
        after.directory.expect("目录").used(),
        1,
        "换完只剩新密码这一把"
    );

    let _ = std::fs::remove_dir_all(&work);
}

/// 造一棵可管理的树，返回 (工作目录, 密文根)。
fn managed_tree(tag: &str, keks: &[Kek], kinds: &[SlotKind]) -> (PathBuf, PathBuf) {
    let work = tmp(tag);
    let src = work.join("源");
    make_src(&src);
    let out = work.join("out");
    std::fs::create_dir_all(&out).expect("建输出目录");
    let rep = encrypt_tree(&src, &out, keks, &SALT, &opts(Some(managed_dir(kinds))), None)
        .expect("加密");
    (work, rep.root)
}

/// 核对一把钥匙能不能打开这棵树的**每一份**边车与**每一个**文件。
///
/// 两层都要查：只查边车的话，「目录名看不到、文件照样打得开」会被当成已撤销。
fn opens_everything(root: &Path, k: &Kek) -> (bool, bool) {
    let (mut all, mut any) = (true, false);
    let mut stack = vec![root.to_path_buf()];
    let mut mark = |ok: bool| {
        all &= ok;
        any |= ok;
    };
    while let Some(dir) = stack.pop() {
        mark(omy_core::tree::tree_slots(&dir, &[k.duplicate()], &SALT, CIPHER).is_ok());
        for e in std::fs::read_dir(&dir).expect("列目录").flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "omy") {
                let data = std::fs::read(&p).expect("读文件");
                mark(omy_core::file::open(&data, &[k.duplicate()]).is_ok());
            }
        }
    }
    (all, any)
}

fn rekey(root: &Path, unlock: &Kek, keep: &[Kek], others: OtherSlots, kind: SlotKind) {
    let rep = omy_core::tree::rekey_tree_with_progress(
        root,
        &[unlock.duplicate()],
        keep,
        omy_core::tree::RekeyParams {
            vault_salt: &SALT,
            cipher: CIPHER,
            rotate: false,
            others,
            newcomer: kind,
        },
        None,
    )
    .expect("改写");
    assert!(rep.is_complete(), "{:?}", rep.failed);
}

const CIPHER: CipherId = CipherId::ChaCha20Poly1305;

#[test]
fn changing_the_password_keeps_the_recovery_code() {
    // 改密码会按新密码重建边车，恢复码没搬过去：它还开得了每个文件，却打不开
    // 目录名，界面报「密码不对」。用户只会在真忘了新密码那天发现兜底没了。
    let (owner, reco) = (kek("owner"), kek("reco"));
    let (work, root) = managed_tree(
        "chg-reco",
        &[owner.duplicate(), reco.duplicate()],
        &[SlotKind::Vault, SlotKind::Recovery],
    );
    let fresh = kek("fresh");
    rekey(&root, &owner, &[fresh.duplicate()], OtherSlots::Carry, SlotKind::Vault);

    assert_eq!(opens_everything(&root, &fresh), (true, true), "新密码要处处能用");
    assert_eq!(opens_everything(&root, &reco), (true, true), "恢复码要处处能用");
    assert_eq!(
        opens_everything(&root, &owner),
        (false, false),
        "旧密码一处都不能剩——剩在边车里就还能列出全部目录名"
    );
    let dir = omy_core::tree::tree_slots(&root, &[fresh], &SALT, CIPHER)
        .expect("读槽位")
        .directory
        .expect("仍是可管理模式");
    assert_eq!(dir.get(0).expect("slot 0").kind, SlotKind::Vault);
    assert_eq!(dir.get(1).expect("slot 1").kind, SlotKind::Recovery, "清单里也要还在");
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn deniable_tree_change_also_revokes_the_directory_names() {
    // 可否认模式的边车原来把「认不出来」的旧包裹全搬过去，其中就有正在作废的
    // 旧密码：文件打不开了，目录名却照样能列出来。
    let (owner, reco, fresh) = (kek("owner"), kek("reco"), kek("fresh"));
    let work = tmp("den-chg");
    let src = work.join("源");
    make_src(&src);
    let out = work.join("out");
    std::fs::create_dir_all(&out).expect("建输出目录");
    let root = encrypt_tree(
        &src, &out, &[owner.duplicate(), reco.duplicate()], &SALT, &opts(None), None,
    )
    .expect("加密")
    .root;
    rekey(&root, &owner, &[fresh.duplicate()], OtherSlots::Carry, SlotKind::Vault);
    assert_eq!(opens_everything(&root, &owner), (false, false));
    assert_eq!(opens_everything(&root, &reco), (true, true));
    assert_eq!(opens_everything(&root, &fresh), (true, true));
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn keys_added_to_a_tree_land_on_one_slot_with_their_kind() {
    // 依次挂上设备密钥、恢复码，再改密码、再用恢复码重设。每一步之后，清单里
    // 的下标都必须同时是边车与每个文件里的下标，否则按下标删除会删错人。
    let (owner, dev, reco) = (kek("owner"), kek("dev"), kek("reco"));
    let (work, root) = managed_tree("kinds", &[owner.duplicate()], &[SlotKind::Vault]);
    rekey(&root, &owner, &[owner.duplicate(), dev.duplicate()], OtherSlots::Carry, SlotKind::Device);
    rekey(
        &root,
        &owner,
        &[owner.duplicate(), reco.duplicate()],
        OtherSlots::Carry,
        SlotKind::Recovery,
    );
    for k in [&owner, &dev, &reco] {
        assert_eq!(opens_everything(&root, k), (true, true), "三把都要处处能用");
    }
    let info = omy_core::tree::tree_slots(&root, &[reco.duplicate()], &SALT, CIPHER).expect("读");
    assert_eq!(info.current, 2);
    let dir = info.directory.expect("目录");
    assert_eq!(dir.get(1).expect("1").kind, SlotKind::Device);
    assert_eq!(dir.get(2).expect("2").kind, SlotKind::Recovery);

    // 恢复码重设：日常密码与设备密钥都作废，恢复码还在
    let new = kek("new");
    rekey(
        &root,
        &reco,
        &[new.duplicate(), reco.duplicate()],
        OtherSlots::KeepRecovery,
        SlotKind::Vault,
    );
    assert_eq!(opens_everything(&root, &new), (true, true));
    assert_eq!(opens_everything(&root, &reco), (true, true));
    assert_eq!(opens_everything(&root, &owner), (false, false), "忘掉的旧密码要作废");
    assert_eq!(opens_everything(&root, &dev), (false, false));
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn failed_removal_stays_listed_so_it_can_be_retried() {
    // 有文件改不动时，槽位清单里那把钥匙必须还在。
    //
    // 不这样会怎样：清单里已经没有它，剩下的文件却还能用它打开，而界面上
    // 再也没有入口去删——再点一次只会得到「那个槽是空的」。
    let (owner, mate) = (kek("owner"), kek("mate"));
    let (work, root) = managed_tree(
        "rm-fail",
        &[owner.duplicate(), mate.duplicate()],
        &[SlotKind::Vault, SlotKind::Vault],
    );
    // 放一个打不开的密文进去，代替「文件被占用或损坏」
    let bad = root.join("bad.omy");
    std::fs::write(&bad, b"OMYFILE broken").expect("写坏文件");
    let rep = omy_core::tree::tree_remove_slot(&root, &[owner.duplicate()], 1, &SALT, CIPHER)
        .expect("调用本身成功");
    assert_eq!(rep.failed.len(), 1);
    let kind = |k: &Kek| {
        let info = omy_core::tree::tree_slots(&root, &[k.duplicate()], &SALT, CIPHER).expect("读");
        info.directory.expect("目录").get(1).expect("slot 1").kind
    };
    assert_eq!(kind(&owner), SlotKind::Vault, "没删完就要还列着");

    std::fs::remove_file(&bad).expect("处理掉坏文件");
    let rep = omy_core::tree::tree_remove_slot(&root, &[owner.duplicate()], 1, &SALT, CIPHER)
        .expect("再删一次");
    assert!(rep.is_complete(), "{:?}", rep.failed);
    assert_eq!(kind(&owner), SlotKind::Empty);
    assert_eq!(opens_everything(&root, &mate), (false, false));
    let _ = std::fs::remove_dir_all(&work);
}

fn files_of(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(root).expect("遍历").flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(files_of(&p));
        } else if p.extension().is_some_and(|x| x == "omy") {
            out.push(p);
        }
    }
    out
}

/// 把密文正文里的一个字节翻转，头部不动——能打开、但内容校验过不去。
fn corrupt_payload(p: &Path) {
    let mut b = std::fs::read(p).expect("读");
    let last = b.len().saturating_sub(1);
    if let Some(x) = b.get_mut(last) {
        *x ^= 1;
    }
    std::fs::write(p, b).expect("写");
}

#[test]
fn one_damaged_file_does_not_stop_the_rest() {
    // 遇到坏文件就中止的话，排在它后面的几万个好文件都拿不出来，用户看到
    // 「还原失败」只会以为整棵树都坏了。
    let work = tmp("damaged");
    let src = work.join("src");
    make_src(&src);
    let cipher = CipherId::ChaCha20Poly1305;
    let root = encrypt_tree(&src, &work.join("enc"), &[kek("pw")], &SALT, &opts(None), None).expect("加密").root;
    let bad = files_of(&root).into_iter().next().expect("至少一个文件");
    corrupt_payload(&bad);

    let rep = omy_core::tree::decrypt_tree(&root, &work.join("out"), &[kek("pw")], &SALT, cipher, None).expect("整体不该失败");
    assert_eq!(rep.files, 1, "没坏的那个必须还原出来");
    assert_eq!(rep.failed.iter().map(|f| &f.0).collect::<Vec<_>>(), [&bad], "坏的必须点名");
    let written = std::fs::read_dir(&rep.root).expect("读").count() + std::fs::read_dir(rep.root.join("子目录")).expect("读").count();
    assert_eq!(written, 2, "坏文件不能留下半成品或临时文件：只该有子目录与那一个好文件");
}

#[test]
fn verifying_a_tree_writes_nothing() {
    // 密文常放在网盘同步目录里。校验时把明文写到旁边再删，那几秒里就已经
    // 被同步走了。
    let work = tmp("verify");
    let src = work.join("src");
    make_src(&src);
    let cipher = CipherId::ChaCha20Poly1305;
    let enc = work.join("enc");
    let root = encrypt_tree(&src, &enc, &[kek("pw")], &SALT, &opts(None), None).expect("加密").root;
    std::fs::remove_dir_all(&src).expect("删原件，之后出现的明文都是校验写的");

    let rep = omy_core::tree::verify_tree_with_keys(&root, &[kek("pw")], &[], &SALT, cipher).expect("校验");
    assert_eq!((rep.files, rep.dirs, rep.failed.len()), (2, 2, 0));
    assert_eq!(std::fs::read_dir(&enc).expect("读").count(), 1, "密文旁边不能多出东西");

    corrupt_payload(files_of(&root).first().expect("文件"));
    let rep = omy_core::tree::verify_tree_with_keys(&root, &[kek("pw")], &[], &SALT, cipher).expect("校验");
    assert_eq!(rep.failed.len(), 1, "坏文件必须查得出来，否则「校验通过」没有意义");
}

#[test]
fn rotating_the_outer_tree_keeps_a_nested_tree_readable() {
    // 加密文件夹里又放着一个单独加密的文件夹。它有自己的目录密钥，轮换外层时
    // 若换成外层的，内层的目录名就永远解不开了——文件内容还在，名字没了。
    let work = tmp("nested");
    let src = work.join("src");
    make_src(&src);
    let cipher = CipherId::ChaCha20Poly1305;
    let k = || kek("pw");
    let outer = encrypt_tree(&src, &work.join("enc"), &[k()], &SALT, &opts(None), None).expect("外层").root;
    let inner_src = work.join("内层");
    make_src(&inner_src);
    encrypt_tree(&inner_src, &outer, &[k()], &SALT, &opts(None), None).expect("内层");

    let params = omy_core::tree::RekeyParams {
        vault_salt: &SALT,
        cipher,
        rotate: true,
        others: OtherSlots::Carry,
        newcomer: SlotKind::Vault,
    };
    let rep = omy_core::tree::rekey_tree_with_progress(&outer, &[k()], &[kek("new")], params, None).expect("轮换");
    assert!(rep.is_complete(), "{:?}", rep.failed);

    let inner = std::fs::read_dir(&outer)
        .expect("读")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .find_map(|p| omy_core::tree::decrypt_tree(&p, &work.join("inner-out"), &[kek("new")], &SALT, cipher, None).ok().filter(|r| r.root.ends_with("内层")))
        .expect("内层的目录名必须仍能用新密码解开");
    assert_eq!((inner.files, inner.failed.len()), (2, 0));
}
