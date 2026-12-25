//! 树形模式：逐文件加密并保持目录结构（文档 05 §3，决策 D-05）。
//!
//! # 与容器模式的关系
//!
//! 这是文档 05 §1 里两种文件夹模式中的**模式 B**。容器模式
//! （[`crate::pack`]）把整棵树塞进一个 `.omy`，树形模式在磁盘上保留结构：
//!
//! ```text
//! 明文               容器模式              树形模式
//! 工作资料/     →   a4332ff0.omy    →    MFZWIZLTOQ.omy/
//! ├── 文档/          （单个文件）          ├── NBSWY3DPFQ.omy/
//! │   └── 报告.docx                       │   └── ONXW2ZLUNBSGK.omy
//! └── 照片/                               └── PB2GK3TUN5XA.omy/
//! ```
//!
//! 取舍不是「哪个更好」，两个方向都有人需要（所以 D-05 决定都做）：
//!
//! | | 容器 | 树形 |
//! |---|---|---|
//! | 目录结构 | 完全隐藏 | **泄露文件数、大小、树深度** |
//! | 改一个文件 | 重写整包 | 只重写那一个 |
//! | 云盘同步 | 每次全量 | 增量 |
//! | 单独分享一个文件 | 不行 | 可以 |
//! | 损坏影响面 | 头部坏了全丢 | 只影响那一个 |
//!
//! # 泄露的元数据必须告知用户（N6）
//!
//! 3.2 GB、1247 个文件的目录用树形模式加密后，旁观者能数出文件个数、看出
//! 每个文件的大致尺寸、看出目录有几层。看不到名字和内容，但**看得到形状**。
//! 「照片/2023/私人/」下躺着 400 个 2–5 MB 的文件，即使名字全是乱码也已经
//! 说明了不少事。
//!
//! 这属于威胁模型 N6 已声明的非目标。UI 必须直说，不能让用户以为选了加密
//! 就什么都藏住了——[`TreeReport::leak_notice`] 提供统一的告知文案。
//!
//! # 为什么遍历逻辑抽出来共用
//!
//! 打包时的几个决策——按名字稳定排序、用 `symlink_metadata` 而不是
//! `metadata`、跳过符号链接与非普通文件、深度上限——两种模式必须完全一致。
//! 各写一份的话，哪天给容器模式修了「跳过 socket 文件」，树形模式还在按
//! 老样子处理，同一个目录用两种模式加密会得到不同的内容集合。
//!
//! 所以 [`walk_dir`] 由本模块与 [`crate::pack`] 共用，判定规则只有一处。

use crate::crypto::{CipherId, Kek, NONCE_LEN};
use crate::dirname::{DIRNAME_SIDECAR, EncryptedDirname, looks_encrypted};
use crate::error::{Error, Result};
use crate::file::{EncryptOptions, RandomMaterial};
use crate::pack::{ProgressFn, SkipReason, SkippedEntry, walk_dir};
use std::path::{Path, PathBuf};

/// 树形模式加密的结果。
#[derive(Debug, Default)]
pub struct TreeReport {
    /// 加密后的根目录（磁盘路径，名字已加密）。
    pub root: PathBuf,
    /// 成功加密的文件数。
    pub files: usize,
    /// 创建的目录数。
    pub dirs: usize,
    /// 需要边车文件才能还原的超长目录名数量。
    ///
    /// 单独报出来是因为它有运维含义：这些目录一旦丢了 `.omy-name`
    /// 就再也认不出原名，用户可能想缩短目录层级重来一次。
    pub long_names: usize,
    /// 被跳过的条目，需如实展示。
    pub skipped: Vec<SkippedEntry>,
    /// 还原时失败的条目：密文路径与原因。非空表示这棵树**没有完整还原**。
    pub failed: Vec<(PathBuf, String)>,
    /// 因平台限制或重名而改了名的条目（原名）。
    pub adjusted: Vec<String>,
}

impl TreeReport {
    /// 树形模式泄露元数据的统一告知文案（N6）。
    ///
    /// 放在 core 而不是各前端：CLI 与 GUI 说法不一致会让人以为是两种不同的
    /// 行为。措辞刻意具体——「泄露元数据」这种说法用户无法据此判断风险，
    /// 「别人能数出你有多少文件」才能。
    #[must_use]
    pub const fn leak_notice() -> &'static str {
        "逐个加密模式下，别人能看到你有多少文件、每个文件多大、目录有几层，但看不到文件名和内容。"
    }
}

/// 逐个文件的媒体附加信息回调。
///
/// 入参是该文件的**明文字节**与文件名，返回 `(缩略图, 媒体元信息, moov 副本)`，
/// 不需要就返回三个 `None`。
///
/// # 为什么是回调而不是 core 自己做
///
/// 生成缩略图要靠 `omy-media`，而它是 **LGPL**，core 是主许可——
/// core 依赖它会把许可传染到整个下游。回调把这件事留给调用方：
/// CLI 和 GUI 本来就已经链接了 omy-media。
///
/// 回调在加密循环里**同步调用**，每个文件一次。实现里会起 ffprobe 子进程，
/// 因此大目录会明显变慢；调用方若不需要就传 `None`，那样一个子进程都不会起。
pub type MediaExtrasFn<'a> =
    &'a mut dyn FnMut(&[u8], &str) -> (Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>);

/// 加密一棵目录树。
///
/// `out_parent` 是加密后根目录的**父目录**；根目录名本身会被加密。
///
/// # 内存
///
/// 与容器模式不同，这里**逐个文件**读取和加密，内存占用是单个最大文件的
/// 大小，而不是整棵树。这是树形模式的一个实际优势：容器模式打包 50 GB
/// 目录需要 50 GB 内存，树形模式不需要。
///
/// # Errors
///
/// - 根路径不是目录
/// - 目录名加密失败
/// - 写盘失败（磁盘满、权限不足）
///
/// 单个文件读不出来**不算错误**，记进 `skipped` 继续——与容器模式一致。
pub fn encrypt_tree(
    root: &Path,
    out_parent: &Path,
    keks: &[Kek],
    vault_salt: &[u8; 16],
    opts: &EncryptOptions,
    progress: Option<ProgressFn<'_>>,
) -> Result<TreeReport> {
    encrypt_tree_with_media(root, out_parent, keks, vault_salt, opts, progress, None)
}

/// 与 [`encrypt_tree`] 相同，但为每个文件生成媒体附加信息。
///
/// 不带 `media` 的版本产出的树**没有缩略图**：列表页里这样的相册每一项都是
/// 通用图标。回调语义见 [`MediaExtrasFn`]。
///
/// # Errors
///
/// 与 [`encrypt_tree`] 一致。
pub fn encrypt_tree_with_media(
    root: &Path,
    out_parent: &Path,
    keks: &[Kek],
    vault_salt: &[u8; 16],
    opts: &EncryptOptions,
    mut progress: Option<ProgressFn<'_>>,
    mut media: Option<MediaExtrasFn<'_>>,
) -> Result<TreeReport> {
    if !root.is_dir() {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "encrypt_tree expects a directory",
        )));
    }
    if keks.is_empty() && opts.public_keys.is_empty() {
        return Err(Error::TooManySlots { got: 0, max: 8 });
    }
    crate::asymmetric::validate_public_keys(&opts.public_keys)?;
    if keks.len() > crate::header::SLOT_COUNT { return Err(Error::TooManySlots { got: keks.len(), max: crate::header::SLOT_COUNT }); }

    // 整棵树共用一个随机目录密钥，它被每把 KEK 各包一份写进边车。
    //
    // 不再用 DirnameKey::derive(keks[0])：那样目录名只有第一把钥匙能解开，
    // 后面的密码能打开每个文件却看不见目录结构，decrypt 报的是
    // 「content hash mismatch」——用户看到的是「文件损坏」。多密码与恢复码
    // 在树上用不了，根因都在这里
    let dk = crate::dirsidecar::DirKey::generate();

    let root_name = root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| String::from("folder"));

    let mut rep = TreeReport::default();

    // 根目录名也要加密，否则最外层直接暴露「工作资料」
    let enc_root =
        crate::dirname::encrypt_dirname_with(&root_name, &dk, &random_nonce(), opts.cipher)?;
    let out_root = out_parent.join(&enc_root.disk_name);
    create_encrypted_dir(&out_root, &enc_root, &mut rep)?;
    // 槽位目录只在加密时确定一次，整棵树共用。每个密文目录各写一份，
    // 与 DK 包裹同理——任一子目录被单独拷走仍要能自洽
    let tree_slot_dir = match &opts.slot_directory {
        Some(raw) => Some(crate::slotdir::SlotDirectory::decode(raw)?),
        None => None,
    };
    write_keys_sidecar(&out_root, keks, &dk, vault_salt, opts, tree_slot_dir.as_ref())?;
    rep.root = out_root.clone();

    // 明文相对路径 → 密文磁盘路径。目录必须先建好，子项才知道该往哪写；
    // 而 walk_dir 保证父目录先于子项被访问，所以查表时一定已经有值
    let mut mapping: std::collections::HashMap<Vec<String>, PathBuf> =
        std::collections::HashMap::new();
    mapping.insert(Vec::new(), out_root.clone());

    let mut walk_skipped = Vec::new();
    walk_dir(root, &mut walk_skipped, &mut |item| {
        let Some(parent_rel) = item.comps.split_last().map(|(_, p)| p.to_vec()) else {
            return Ok(());
        };
        let Some(parent_out) = mapping.get(&parent_rel).cloned() else {
            // 父目录不在表里说明它被跳过了（读不出来 / 太深），
            // 子项自然也进不去。如实记录而不是静默丢弃
            rep.skipped.push(SkippedEntry {
                path: item.comps.join("/"),
                reason: SkipReason::Unreadable,
            });
            return Ok(());
        };
        let Some(name) = item.comps.last() else {
            return Ok(());
        };

        if item.link_target.is_some() {
            // 树形模式存不了链接：每个条目落成独立 `.omy` 文件，没有容器
            // 索引那样的地方记录链接目标。容器模式能存（见 `pack_folder`）。
            //
            // 必须显式跳过，不能落到下面的分支去：那里会 `std::fs::read`，
            // 而它跟随链接，于是**目标的内容**会被加密成一个普通文件，还原
            // 出来内容看着对、类型却错了——静默的错误结果。
            rep.skipped.push(SkippedEntry {
                path: item.comps.join("/"),
                reason: SkipReason::Symlink,
            });
            return Ok(());
        }

        if item.is_dir {
            // 子目录共用同一个 DK，但**每个目录都要写一份边车**。
            //
            // 只在根上放一份会更省，但那样任何一个子目录被单独拷出来就
            // 再也解不开名字了——而「把某个子目录单独发给别人」是完全
            // 正常的用法。边车与目录同进退，是它放在目录内部的全部意义
            let enc =
                crate::dirname::encrypt_dirname_with(name, &dk, &random_nonce(), opts.cipher)?;
            let dir_out = parent_out.join(&enc.disk_name);
            create_encrypted_dir(&dir_out, &enc, &mut rep)?;
            write_keys_sidecar(
                &dir_out,
                keks,
                &dk,
                vault_salt,
                opts,
                tree_slot_dir.as_ref(),
            )?;
            mapping.insert(item.comps.clone(), dir_out);
        } else {
            let Ok(data) = std::fs::read(&item.path) else {
                rep.skipped.push(SkippedEntry {
                    path: item.comps.join("/"),
                    reason: SkipReason::Unreadable,
                });
                return Ok(());
            };
            let size = data.len() as u64;

            // 每个文件独立加密：独立 FEK、独立 file_uuid。
            // 文件名写进它自己的 TLV，磁盘名只保留密文哈希——
            // 文件名不需要 base32 那套（有 TLV 可用），用哈希更短
            let mut fopts = opts.clone();
            fopts.filename = Some(name.clone());
            // 媒体附加信息逐文件生成。
            //
            // 必须在这里覆盖，不能只依赖 `opts`：调用方传进来的那份是整棵树
            // 共用的，里面的 thumbnail 之类要么为空，要么是上一个文件的——
            // 后者会把 A 的缩略图写进 B。
            if let Some(cb) = media.as_deref_mut() {
                let (thumb, meta, moov) = cb(&data, name);
                fopts.thumbnail = thumb;
                fopts.media_meta = meta;
                fopts.moov_cache = moov;
            }
            let rnd = RandomMaterial::generate();
            let enc = crate::file::encrypt(&data, keks, vault_salt, &fopts, &rnd)?;

            // 磁盘名取 file_uuid 的十六进制：唯一、定长、不泄露原名长度。
            // 不用文件名的哈希：同名文件会得到同名密文，泄露「这两个文件同名」
            let disk_name = format!("{}.omy", hex16(&rnd.file_uuid));
            crate::fsatomic::write_atomic(&parent_out.join(&disk_name), &enc.bytes)?;

            rep.files = rep.files.saturating_add(1);
            if let Some(cb) = progress.as_deref_mut() {
                cb(&item.comps.join("/"), size);
            }
        }
        Ok(())
    })?;

    rep.skipped.extend(walk_skipped);
    Ok(rep)
}

/// 往一个密文目录里写钥匙包裹边车。
///
/// 每个密文目录都有一份，内容相同（同一棵树共用一个 DK）。冗余是刻意的，
/// 换来的是「任何一个子目录被单独拷走仍能解开名字」。
fn write_keys_sidecar(
    dir: &Path,
    keks: &[Kek],
    dk: &crate::dirsidecar::DirKey,
    vault_salt: &[u8; 16],
    opts: &EncryptOptions,
    slot_dir: Option<&crate::slotdir::SlotDirectory>,
) -> Result<()> {
    let blob = crate::dirsidecar::build_sidecar_with_public_keys(
        keks, dk, vault_salt, &random_nonce(), opts.cipher, opts.argon2, slot_dir, &opts.public_keys,
    )?;
    crate::fsatomic::write_atomic(&dir.join(crate::dirsidecar::KEYS_SIDECAR), &blob)?;
    Ok(())
}

/// 改写一份边车里「谁能解开目录名」。
///
/// 与文件的 slot 区走同一套判断（[`crate::keyslot::plan_slots`]）。两处语义不
/// 一致时会出现半残状态：恢复码开得了每个文件，却打不开目录名；或者已经
/// 作废的旧密码仍能列出全部目录名。
fn rewrite_keys_sidecar(dir: &Path, ctx: &RekeyCtx<'_>) -> Result<()> {
    use crate::dirsidecar as sc;
    let path = dir.join(sc::KEYS_SIDECAR);
    let raw = std::fs::read(&path).ok();
    // 旧格式也不能重建：里面的 DK 是好的，盖掉以后连旧版本都打不开目录名了
    if let Some(b) = &raw {
        sc::check_version(b)?;
    }
    // 带公钥授权的边车坏了不能当成「没有边车」重建：那样会静默丢掉全部公钥
    if raw.as_deref().is_some_and(|b| sc::has_public_access(b) && !sc::is_sidecar(b)) {
        return Err(Error::HeaderMacMismatch);
    }
    let old = raw.filter(|b| sc::is_sidecar(b));

    let blob = match old {
        // 轮换换掉了每个文件的 FEK，能打开它们的只剩 keep，槽位也从 0 重排，
        // 边车跟着重建。边车丢了或坏了时同样只能重建
        None => fresh_sidecar(ctx, ctx.dk)?,
        Some(old) => {
            let open = |k: &Kek| {
                sc::open_sidecar_at(&old, &[k.duplicate()], ctx.vault_salt, ctx.cipher).ok()
            };
            // 上次只改成一半的树，这份边车可能已经换成 keep 里的钥匙了
            let (unlocked, dk) = ctx
                .unlock
                .iter()
                .find_map(|k| open(k).map(|(dk, _, _)| (Some(k), dk)))
                .or_else(|| ctx.keep.iter().find_map(|k| open(k).map(|(dk, _, _)| (None, dk))))
                .ok_or(Error::NoMatchingSlot)?;
            if ctx.rotate {
                // 用这个目录**自己的** DK。树里可能套着另一棵单独加密的树，它的
                // 目录名是用它自己的 DK 加密的；换成外层的，那些名字就永远
                // 解不开了。公钥授权与密码无关，原样保留
                let fresh = fresh_sidecar(ctx, &dk)?;
                let blob = sc::preserve_public_access(&old, fresh, &dk)?;
                return crate::fsatomic::write_atomic(&path, &blob);
            }
            let directory = if sc::is_managed(&old) {
                Some(sc::read_slot_directory(&old, &dk, ctx.vault_salt)?)
            } else {
                None
            };
            let layout = crate::keyslot::plan_slots(
                ctx.keep,
                unlocked,
                &|k, i| sc::opens_slot(&old, k, i, ctx.vault_salt, ctx.cipher),
                directory.as_ref(),
                ctx.others,
                ctx.newcomer,
            )?;
            sc::rewrite_sidecar(
                &old,
                &layout.plans,
                layout.directory.as_ref(),
                &dk,
                ctx.vault_salt,
                ctx.cipher,
            )?
        }
    };
    crate::fsatomic::write_atomic(&path, &blob)?;
    Ok(())
}

/// 只含 `keep` 的新边车，钥匙依次占 slot 0..n，与轮换后的文件一致。
///
/// 模式跟着整棵树走：可管理的树不能因此静默退回可否认模式，用户只会在下次
/// 想精确删某个协作者时发现能力没了。
fn fresh_sidecar(ctx: &RekeyCtx<'_>, dk: &crate::dirsidecar::DirKey) -> Result<Vec<u8>> {
    let nonce = random_nonce();
    if !ctx.managed {
        return crate::dirsidecar::build_sidecar(
            ctx.keep, dk, ctx.vault_salt, &nonce, ctx.cipher,
        );
    }
    let mut dir = crate::slotdir::SlotDirectory::new();
    for i in 0..ctx.keep.len().min(crate::header::SLOT_COUNT) {
        dir.set(i, crate::slotdir::SlotEntry::of(crate::slotdir::SlotKind::Vault))?;
    }
    crate::dirsidecar::build_sidecar_managed(
        ctx.keep, &dir, dk, ctx.vault_salt, &nonce, ctx.cipher,
    )
}

/// 从一个密文目录读出 DK。
///
/// # Errors
///
/// - 边车文件不存在或读不出来
/// - [`Error::NoMatchingSlot`]：手头的钥匙都打不开它
pub(crate) fn read_keys_sidecar(
    dir: &Path,
    keks: &[Kek],
    vault_salt: &[u8; 16],
    cipher: CipherId,
) -> Result<crate::dirsidecar::DirKey> {
    let blob = std::fs::read(dir.join(crate::dirsidecar::KEYS_SIDECAR))?;
    let (dk, _nonce) = crate::dirsidecar::open_sidecar(&blob, keks, vault_salt, cipher)?;
    Ok(dk)
}

/// 一棵树的槽位清单。
#[derive(Debug)]
pub struct TreeSlots {
    /// 是不是可管理模式。false 时 `directory` 为 `None`。
    pub managed: bool,
    /// 槽位目录。可否认模式下为 `None`——那不是「读取失败」，是设计如此。
    pub directory: Option<crate::slotdir::SlotDirectory>,
    /// 手头这把钥匙占的槽位下标。
    pub current: usize,
}

/// 读取一棵树的槽位清单。
///
/// 与单文件的 `OpenedFile::slot_directory` 对应。需要能解开边车的钥匙：
/// 槽位目录是用 DK 加密的，而 DK 本身要靠钥匙才能解出来。
///
/// # Errors
///
/// 边车不存在、读不了、或所有钥匙都解不开时返回错误。
pub fn tree_slots(
    root: &Path,
    keks: &[Kek],
    vault_salt: &[u8; 16],
    cipher: CipherId,
) -> Result<TreeSlots> {
    let blob = std::fs::read(root.join(crate::dirsidecar::KEYS_SIDECAR))?;
    let (dk, _nonce, at) =
        crate::dirsidecar::open_sidecar_at(&blob, keks, vault_salt, cipher)?;
    if !crate::dirsidecar::is_managed(&blob) {
        return Ok(TreeSlots { managed: false, directory: None, current: at });
    }
    let dir = crate::dirsidecar::read_slot_directory(&blob, &dk, vault_salt)?;
    Ok(TreeSlots { managed: true, directory: Some(dir), current: at })
}

/// 在可管理模式下精确撤销某一把钥匙。
///
/// 边车与**每个文件**都要改。边车只管目录名：只清边车的话，对方看不到文件夹
/// 名字，却照样能用原来的密码打开里面每一个文件。所以耗时与文件数成正比，
/// 不过每个文件只改头部，不重写载荷。
///
/// 先改文件、最后改边车。中途有文件改不动就不碰边车：槽位清单里那把钥匙还在，
/// 用户处理完原因可以再删一次。反过来的话清单里已经没有它，剩下的文件就再也
/// 没有入口去撤销了。
///
/// 已经复制出去的旧文件不受影响，那是独立的密文。
///
/// # Errors
///
/// - 不是可管理模式、或手头钥匙解不开边车
/// - `slot` 正是当前这把钥匙所在的槽（删掉自己之后就没法继续操作了）
/// - 目标槽本来就是空的
///
/// 单个文件的失败记进 `failed`，此时撤销**没有完成**。
pub fn tree_remove_slot(
    root: &Path,
    keks: &[Kek],
    slot: usize,
    vault_salt: &[u8; 16],
    cipher: CipherId,
) -> Result<RekeyReport> {
    let info = tree_slots(root, keks, vault_salt, cipher)?;
    let Some(dir) = info.directory else {
        return Err(Error::MalformedTlv {
            tlv_type: 0,
            reason: "this tree is in deniable mode; slots cannot be removed individually",
        });
    };
    if slot == info.current {
        return Err(Error::MalformedTlv {
            tlv_type: 0,
            reason: "refusing to remove the key currently in use",
        });
    }
    if !dir.get(slot).is_some_and(|e| e.kind.is_occupied()) {
        return Err(Error::MalformedTlv {
            tlv_type: 0,
            reason: "that slot is already empty",
        });
    }

    let mut rep = RekeyReport { root: root.to_path_buf(), ..RekeyReport::default() };
    visit_tree(root, &mut |p, is_dir| {
        if is_dir {
            return;
        }
        match clear_file_slot(p, keks, slot) {
            Ok(()) => rep.changed = rep.changed.saturating_add(1),
            Err(e) => rep.failed.push((p.to_path_buf(), e.to_string())),
        }
    });
    if !rep.is_complete() {
        return Ok(rep);
    }

    // 每个密文目录各改一份。逐个而不是只改根：任一子目录被单独拷走时
    // 也要拒绝那把被删的钥匙，否则「删掉了」只在根目录成立
    visit_tree(root, &mut |p, is_dir| {
        // 不是我们加密的目录没有边车可改
        if !is_dir || !p.join(crate::dirsidecar::KEYS_SIDECAR).exists() {
            return;
        }
        if let Err(e) = clear_sidecar_slot(p, keks, slot, vault_salt, cipher) {
            rep.failed.push((p.to_path_buf(), e.to_string()));
        }
    });
    Ok(rep)
}

/// 全部保留、只清掉一个槽的方案。
fn plans_clearing(slot: usize) -> Vec<crate::keyslot::SlotPlan> {
    use crate::keyslot::SlotPlan;
    (0..crate::header::SLOT_COUNT)
        .map(|i| if i == slot { SlotPlan::Clear } else { SlotPlan::Keep })
        .collect()
}

/// 从一个文件里清掉指定的槽。
///
/// 不看文件自己的目录说那个槽占没占：旧版本改写树里的文件时没有同步目录，
/// 它可能说是空的而其实有人。
fn clear_file_slot(path: &Path, keks: &[Kek], slot: usize) -> Result<()> {
    let data = crate::scan::read_header_area(path)?;
    let opened = crate::file::open(&data, keks)?;
    if usize::from(opened.slot_index) == slot {
        return Err(Error::MalformedTlv {
            tlv_type: 0,
            reason: "this file has the key currently in use in that slot",
        });
    }
    let mut dir = opened.slot_directory()?;
    dir.set(slot, crate::slotdir::SlotEntry::empty())?;
    let out = crate::keyslot::rewrite_slots_managed(&data, keks, &plans_clearing(slot), &dir)?;
    // 顺序不能反：先确认当前钥匙还能打开，再覆盖原文件
    crate::file::open(&out.bytes, keks)?;
    crate::file::replace_header_file(path, &out.bytes)?;
    Ok(())
}

/// 从一个目录的边车里清掉指定的槽。
fn clear_sidecar_slot(
    dir: &Path,
    keks: &[Kek],
    slot: usize,
    vault_salt: &[u8; 16],
    cipher: CipherId,
) -> Result<()> {
    let path = dir.join(crate::dirsidecar::KEYS_SIDECAR);
    let blob = std::fs::read(&path)?;
    let (dk, _) = crate::dirsidecar::open_sidecar(&blob, keks, vault_salt, cipher)?;
    let mut after = crate::dirsidecar::read_slot_directory(&blob, &dk, vault_salt)?;
    after.set(slot, crate::slotdir::SlotEntry::empty())?;
    let out = crate::dirsidecar::rewrite_sidecar(
        &blob, &plans_clearing(slot), Some(&after), &dk, vault_salt, cipher,
    )?;
    crate::fsatomic::write_atomic(&path, &out)?;
    Ok(())
}

/// 建目录并在需要时写入边车文件。
fn create_encrypted_dir(path: &Path, enc: &EncryptedDirname, rep: &mut TreeReport) -> Result<()> {
    std::fs::create_dir_all(path)?;
    rep.dirs = rep.dirs.saturating_add(1);
    // 超长名的完整密文必须落盘，否则该目录名永远无法还原。
    // 这一步失败要报错而不是忽略——忽略的话用户拿到一个解不开名字的目录
    if let Some(sc) = &enc.sidecar {
        crate::fsatomic::write_atomic(&path.join(DIRNAME_SIDECAR), sc)?;
        rep.long_names = rep.long_names.saturating_add(1);
    }
    Ok(())
}

/// 还原一棵加密目录树。
///
/// `enc_root` 是密文根目录，`out_parent` 是还原目标的父目录。
///
/// # Errors
///
/// - `enc_root` 不是目录，或名字不像密文目录名
/// - 目录名解密失败（密码不对）
/// - 写盘失败
pub fn decrypt_tree(
    enc_root: &Path,
    out_parent: &Path,
    keks: &[Kek],
    vault_salt: &[u8; 16],
    cipher: CipherId,
    progress: Option<ProgressFn<'_>>,
) -> Result<TreeReport> {
    decrypt_tree_with_keys(enc_root, out_parent, keks, &[], vault_salt, cipher, progress)
}

/// 用密码或私钥还原树形目录，目录名与文件正文使用同一组实际凭据。
///
/// 单个文件坏了不中止：记进 [`TreeReport::failed`]，其余照常还原。一棵树可能
/// 有几万个文件，为一个坏块让其它的都拿不出来，用户只会以为全坏了。
///
/// 同名目录已存在时会替换其中的同名文件，要不要允许由调用方先用
/// [`decrypted_root`] 检查。
#[allow(clippy::too_many_arguments)]
pub fn decrypt_tree_with_keys(
    enc_root: &Path, out_parent: &Path, keks: &[Kek], private_keys: &[crate::asymmetric::PrivateKey],
    vault_salt: &[u8; 16], cipher: CipherId, mut progress: Option<ProgressFn<'_>>,
) -> Result<TreeReport> {
    if !enc_root.is_dir() {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "decrypt_tree expects a directory",
        )));
    }
    let (dk, cipher, out_root) =
        open_root(enc_root, out_parent, keks, private_keys, vault_salt, cipher)?;
    std::fs::create_dir_all(&out_root)?;

    let mut rep = TreeReport { root: out_root.clone(), dirs: 1, ..TreeReport::default() };
    let mut out = RestoreCtx {
        keks,
        private_keys,
        dk: &dk,
        cipher,
        rep: &mut rep,
        placer: crate::unpack::Placer::default(),
        write: true,
    };
    decrypt_into(enc_root, &out_root, &mut out, &mut progress)?;
    Ok(rep)
}

/// 这棵密文树会还原到 `out_parent` 下的哪个目录。
///
/// # Errors
///
/// 手头的钥匙打不开边车，或目录名损坏时返回。
pub fn decrypted_root(
    enc_root: &Path,
    out_parent: &Path,
    keks: &[Kek],
    private_keys: &[crate::asymmetric::PrivateKey],
    vault_salt: &[u8; 16],
    cipher: CipherId,
) -> Result<PathBuf> {
    open_root(enc_root, out_parent, keks, private_keys, vault_salt, cipher).map(|(_, _, p)| p)
}

/// 校验整棵树能不能完整还原，**不写出任何明文**。
///
/// 原来的做法是真的解到密文旁边的临时目录再删掉。密文常放在网盘同步目录或
/// U 盘上，明文哪怕只出现几秒也会被同步走，中途断电还会一直留着。
///
/// # Errors
///
/// 根目录打不开时返回；单个文件的问题记进 [`TreeReport::failed`]。
pub fn verify_tree_with_keys(
    enc_root: &Path,
    keks: &[Kek],
    private_keys: &[crate::asymmetric::PrivateKey],
    vault_salt: &[u8; 16],
    cipher: CipherId,
) -> Result<TreeReport> {
    let (dk, cipher, _) =
        open_root(enc_root, Path::new(""), keks, private_keys, vault_salt, cipher)?;
    let mut rep = TreeReport { root: enc_root.to_path_buf(), dirs: 1, ..TreeReport::default() };
    let mut ctx = RestoreCtx {
        keks,
        private_keys,
        dk: &dk,
        cipher,
        rep: &mut rep,
        placer: crate::unpack::Placer::default(),
        write: false,
    };
    decrypt_into(enc_root, Path::new(""), &mut ctx, &mut None)?;
    Ok(rep)
}

/// 打开根目录边车，给出 (目录密钥, 实际算法, 还原位置)。
fn open_root(
    enc_root: &Path,
    out_parent: &Path,
    keks: &[Kek],
    private_keys: &[crate::asymmetric::PrivateKey],
    vault_salt: &[u8; 16],
    cipher: CipherId,
) -> Result<(crate::dirsidecar::DirKey, CipherId, PathBuf)> {
    // DK 从边车里取。任一把钥匙都能解开它——这正是改造的目的：
    // 不再只认 keks[0]
    let blob = std::fs::read(enc_root.join(crate::dirsidecar::KEYS_SIDECAR))?;
    let (dk, _) = crate::dirsidecar::open_sidecar_with_keys(&blob, keks, private_keys, vault_salt, cipher)?;
    // 带公钥的边车自描述参数，纯公钥的空目录不依赖样本文件。
    let cipher = if blob.get(8) == Some(&crate::dirsidecar::SIDECAR_VERSION_PUBLIC) {
        crate::dirsidecar::public_sidecar_params(&blob)?.cipher
    } else { cipher };

    let enc_name = enc_root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let plain_root = decrypt_dir_name_at(enc_root, &enc_name, &dk, cipher)?;
    // 目录名与文件名一样来自密文，`..` 或绝对路径会把整棵树写到别处
    Ok((dk, cipher, out_parent.join(crate::unpack::sanitize_filename(&plain_root))))
}

/// 还原一棵树时各层共用的东西。
struct RestoreCtx<'a> {
    keks: &'a [Kek],
    private_keys: &'a [crate::asymmetric::PrivateKey],
    dk: &'a crate::dirsidecar::DirKey,
    cipher: CipherId,
    rep: &'a mut TreeReport,
    placer: crate::unpack::Placer,
    /// `false` 表示只校验、不写出任何东西。
    write: bool,
}

/// 目标磁盘写不下去了。继续试其余几万个文件只会得到几万条同样的错误。
fn is_disk_full(e: &Error) -> bool {
    matches!(e, Error::Io(io) if matches!(
        io.kind(),
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
    ))
}

/// 递归还原一层。
///
/// 用递归而不是显式栈：还原时的深度受**密文目录树**限制，而那棵树是我们
/// 自己按 `MAX_DEPTH` 建出来的，不会超。打包侧面对的是用户给的任意目录，
/// 才需要显式栈防爆栈。
fn decrypt_into(
    enc_dir: &Path,
    out_dir: &Path,
    ctx: &mut RestoreCtx<'_>,
    progress: &mut Option<ProgressFn<'_>>,
) -> Result<()> {
    let rd = std::fs::read_dir(enc_dir)?;
    let mut items: Vec<_> = rd.flatten().collect();
    items.sort_by_key(std::fs::DirEntry::file_name);
    if ctx.write {
        // 上次还原到一半被强行结束，临时文件里是明文
        crate::fsatomic::cleanup_stale(out_dir);
    }

    for item in items {
        let name = item.file_name().to_string_lossy().into_owned();
        // 两个边车都是我们自己的记账，不属于用户数据。
        // 漏掉任何一个，还原出来的目录里会多出一个乱码文件
        if name == DIRNAME_SIDECAR || name == crate::dirsidecar::KEYS_SIDECAR {
            continue;
        }
        let path = item.path();
        let Ok(md) = path.symlink_metadata() else {
            ctx.rep.skipped.push(SkippedEntry { path: name, reason: SkipReason::Unreadable });
            continue;
        };

        if md.is_dir() {
            let result = decrypt_dir_name_at(&path, &name, ctx.dk, ctx.cipher).and_then(|plain| {
                let sub_out = out_dir.join(crate::unpack::sanitize_filename(&plain));
                if ctx.write {
                    std::fs::create_dir_all(&sub_out)?;
                    ctx.placer.dir(&sub_out);
                }
                ctx.rep.dirs = ctx.rep.dirs.saturating_add(1);
                decrypt_into(&path, &sub_out, ctx, progress)
            });
            if let Err(e) = result {
                if is_disk_full(&e) {
                    return Err(e);
                }
                ctx.rep.failed.push((path, e.to_string()));
            }
        } else if md.is_file() {
            let Ok(head) = crate::scan::read_header_area(&path) else {
                ctx.rep.skipped.push(SkippedEntry { path: name, reason: SkipReason::Unreadable });
                continue;
            };
            // 不是 omy 文件就跳过：用户可能自己往密文目录里放了东西，
            // 拿它去解密只会得到一堆认证失败的噪音
            if !crate::file::is_omy_file(&head) {
                ctx.rep.skipped.push(SkippedEntry { path: name, reason: SkipReason::NotRegular });
                continue;
            }
            match restore_tree_file(&path, &head, out_dir, ctx) {
                Ok((shown, size)) => {
                    ctx.rep.files = ctx.rep.files.saturating_add(1);
                    if let Some(cb) = progress.as_deref_mut() {
                        cb(&shown, size);
                    }
                }
                Err(e) if is_disk_full(&e) => return Err(e),
                Err(e) => ctx.rep.failed.push((path, e.to_string())),
            }
        }
    }
    Ok(())
}

/// 还原（或只校验）树里的一个文件，返回 (显示名, 明文大小)。
///
/// 只保留一个块窗口，不能因为入口变成整树就把大视频整份密文与明文同时装进
/// 内存。认证与内容哈希通过才原子提交。
fn restore_tree_file(
    path: &Path,
    head: &[u8],
    out_dir: &Path,
    ctx: &mut RestoreCtx<'_>,
) -> Result<(String, u64)> {
    let opened = crate::file::open_with_keys(head, ctx.keks, ctx.private_keys)?;
    let plain_name = opened.filename()?;
    let size = opened.header.plaintext_size;
    let source = crate::source::LocalFileSource::open(path)?;
    if !ctx.write {
        crate::source::decrypt_to_sink(&source, &opened, &mut |_| Ok(()), None)?;
        return Ok((plain_name, size));
    }
    let safe = crate::unpack::sanitize_filename(&plain_name);
    let (at, renamed) = ctx.placer.file(out_dir.join(&safe));
    let mut writer = crate::fsatomic::AtomicWriter::create(&at)?;
    crate::source::decrypt_to_sink(&source, &opened, &mut |b| writer.write_all(b), None)?;
    writer.commit_restored()?;
    if renamed || safe != plain_name {
        ctx.rep.adjusted.push(plain_name);
    }
    Ok((safe, size))
}

/// 解密一个目录的名字，必要时读它内部的长名边车文件。
pub(crate) fn decrypt_dir_name_at(
    dir: &Path,
    disk_name: &str,
    dk: &crate::dirsidecar::DirKey,
    cipher: CipherId,
) -> Result<String> {
    if !looks_encrypted(disk_name) {
        return Err(Error::MalformedTlv {
            tlv_type: 0,
            reason: "directory name is not an encrypted name",
        });
    }
    // 只有截断过的名字才需要长名边车。无条件去读会让每个目录多一次
    // 失败的 open 系统调用，大树上是可观的开销。
    //
    // 注意这个 .omy-name 与钥匙边车 .omy-keys 是两回事：前者存目录名密文，
    // 后者存打开目录名的钥匙
    let long_name = if disk_name.contains('~') {
        Some(std::fs::read(dir.join(DIRNAME_SIDECAR))?)
    } else {
        None
    };
    crate::dirname::decrypt_dirname_with(disk_name, long_name.as_deref(), dk, cipher)
}

/// 生成随机 nonce。
///
/// 走 [`crate::util::fill_random`] 而不是自己碰 `rand_core`：熵源不可用时
/// 的处置策略（快速失败而非降级）只该有一处决定。
fn random_nonce() -> [u8; NONCE_LEN] {
    let mut n = [0u8; NONCE_LEN];
    crate::util::fill_random(&mut n);
    n
}

/// 在密文树里找任意一个加密文件，用来取 vault 参数。
///
/// # 为什么需要它
///
/// 单个 `.omy` 文件的头部自带 `vault_salt` 与 KDF 参数，而**目录没有头部**。
/// 可是解目录名又必须先有 KEK，KEK 又要靠 salt 和参数才能派生——鸡生蛋。
/// 解法是从树里任取一个文件读它的头部：同一个 vault 内这些参数本就一致，
/// 取哪个都一样。
///
/// 三个入口都要用（CLI 解目录、GUI 加密后自动解锁、GUI 浏览解目录名），
/// 所以放在 core 里只留一份。新增判定（比如将来要跳过别的边车文件）
/// 只需改这里。
///
/// 深度优先向下找：根目录下可能只有子目录而没有直接的文件。
/// # 优先选头部能解析的
///
/// 树里可能混进损坏的、或压根不是本格式的 `.omy`。拿它当样本会让整个操作
/// 报「文件已损坏」——而那棵树其余部分完好，本该点名那一个文件、照改剩下的。
/// 更糟的是这个结果**随目录枚举顺序变化**：同一棵树、同一条命令，两次运行
/// 可能给出完全不同的错误。实测遇到过，是最难查的一类不确定性。
///
/// 全都解析不过时退回第一个 `.omy`，让调用方如实报「已损坏」；压根没有
/// `.omy` 才返回 `None`，报「不是密文树」。这三种处境对用户是三件不同的
/// 事——「坏了」和「不是」指向完全不同的排查方向，不该压成同一个结果。
#[must_use]
pub fn find_any_file(root: &Path) -> Option<PathBuf> {
    let mut damaged = None;
    find_sample(root, &mut damaged).or(damaged)
}

/// 深度优先找一个头部能解析的密文文件，顺带记下第一个解析不过的。
fn find_sample(dir: &Path, damaged: &mut Option<PathBuf>) -> Option<PathBuf> {
    // 读不了这一层不代表整棵树没救：继续往别的分支找
    let Ok(rd) = std::fs::read_dir(dir) else {
        return None;
    };
    let mut dirs = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            dirs.push(p);
            continue;
        }
        // 边车文件叫 `.omy-name`，扩展名不是 `omy`，所以不会被误取。
        // 但它确实以 `.omy` 开头，靠「名字含 .omy」判断就会中招
        if !p.extension().is_some_and(|x| x == "omy") {
            continue;
        }
        if header_parses(&p) {
            return Some(p);
        }
        if damaged.is_none() {
            *damaged = Some(p);
        }
    }
    dirs.into_iter().find_map(|d| find_sample(&d, damaged))
}

/// 这个文件的头部能不能解析。
///
/// 只读前面一小段：判断是不是本格式不需要整份文件，而样本文件可能有几个 GB。
fn header_parses(path: &Path) -> bool {
    use std::io::Read as _;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = vec![0u8; crate::scan::MIN_PROBE_SIZE];
    let mut got = 0usize;
    while got < buf.len() {
        let Some(dst) = buf.get_mut(got..) else { break };
        match f.read(dst) {
            Ok(0) => break,
            Ok(n) => got = got.saturating_add(n),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    buf.truncate(got);
    crate::file::peek_header(&buf).is_ok()
}

/// 批量改密码的结果。
#[derive(Debug, Default)]
pub struct RekeyReport {
    /// 成功改写的文件数。
    pub changed: usize,
    /// 早就改好、这次跳过的文件数。上次改到一半断电或被结束，用同样的新旧密码
    /// 再做一次就会遇到它们。
    pub already: usize,
    /// 新钥匙可能顶掉了某个文件上的恢复码或别的密码，
    /// 见 [`crate::keyslot::RewriteOutcome::may_have_evicted`]。
    pub may_have_evicted: bool,
    /// 重新加密了名字的目录数（含根目录）。
    pub dirs_renamed: usize,
    /// 改密码后这棵树的根路径。
    ///
    /// **根目录名会变**：它由 KEK 派生的密钥加密，换密码就得换名字。调用方
    /// 必须用这个值，原来手里的路径已经失效——不返回的话，GUI 刷新列表时
    /// 会指向一个不存在的目录，表现为「改完密码文件夹不见了」。
    pub root: PathBuf,
    /// 失败的：`(路径, 原因)`。
    ///
    /// 逐个记而不是只留一个总的错误码：一棵树里可能只有个别文件出问题
    /// （被别的程序占用、权限不对、单个文件损坏），用户需要知道**是哪些**
    /// 才能去处理，而其余文件已经改好了。
    pub failed: Vec<(PathBuf, String)>,
    /// 是否换掉了文件密钥（轮换）。
    pub payload_rewritten: bool,
    /// 轮换时重写的明文总字节数。非轮换恒为 0。
    pub bytes_rewritten: u64,
}

impl RekeyReport {
    fn record(&mut self, path: &Path, result: core::result::Result<Rekeyed, String>) {
        match result {
            Ok(Rekeyed::Done { written, may_have_evicted }) => {
                self.changed = self.changed.saturating_add(1);
                self.bytes_rewritten = self.bytes_rewritten.saturating_add(written);
                self.may_have_evicted |= may_have_evicted;
            }
            Ok(Rekeyed::Already) => self.already = self.already.saturating_add(1),
            Err(err) => self.failed.push((path.to_path_buf(), err)),
        }
    }

    /// 是否整棵树都改成功了。
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.failed.is_empty()
    }
}

/// 给整棵密文树里的每个文件改密码（增删改），载荷一字节不动。
///
/// `unlock` 用于解开现有文件，`keep` 是改写后应当能打开这些文件的**全部**
/// KEK。语义与 [`crate::keyslot::rewrite_slots`] 完全一致，只是作用于整棵树。
///
/// 目录名也会一并用新密钥重新加密——只改文件会留下一个两个密码都用不了的
/// 状态（新密码开得了文件但解不开目录名，旧密码反之）。所以**根目录名会变**，
/// 新路径在 [`RekeyReport::root`] 里返回。
///
/// # 为什么可以只派生一次 KEK
///
/// 同一棵树里所有文件共用一个 `vault_salt` 与一组 KDF 参数（`encrypt_tree`
/// 把同一个 salt 传给每个文件），所以 Argon2 只需跑一次。这很关键：Argon2
/// 每次几百毫秒，若每个文件都要派生，1000 个文件就是好几分钟。
///
/// 而改写本身只动 384 字节 slot 区 + 32 字节 MAC，所以整棵树的成本约等于
/// 「一次 Argon2 + N 次小文件读写」。
///
/// # 部分失败是**如实报告**，不回滚
///
/// 这是这个操作最需要想清楚的地方。改到第 50 个文件时断电或出错，前 49 个
/// 已经是新密码、后面还是旧密码，于是两个密码各能开一半。
///
/// 三种可能的处理方式，选第三种：
///
/// 1. **回滚**——要先把 N 个文件的原始字节全留一份，一棵大树可能是几十 GB；
///    而且回滚本身也会中途失败，那时状态更难描述。
/// 2. **假装成功**——最糟。用户以为密码已经全换了，实际一半没换；等他哪天
///    用新密码打不开另一半，早已不知道该用哪个旧密码。
/// 3. **如实报告**（本实现）——返回改了哪些、哪些没改。**旧密码不会失效**，
///    所以用户手上一定有一个能打开剩余文件的密码，重跑一次即可补齐。
///
/// 第三种之所以安全，前提是 `keep` 里通常仍包含用户当前用的密码，或者用户
/// 知道旧密码。调用方在文案上必须讲清「哪些文件还是旧密码」，否则用户不知道
/// 该重跑。
///
/// 幂等性：对已经改好的文件重跑会失败（`unlock` 里的旧密码打不开它了），
/// 所以补跑时应当把新旧密码都放进 `unlock`。
///
/// # 为什么不先全部改好再统一落盘
///
/// 那需要把 N 个文件的新字节全部驻留内存。改写只动头部，但 `rewrite_slots`
/// 返回的是**完整文件字节**——一棵 50 GB 的树就是 50 GB 内存。
///
/// # Errors
///
/// - [`Error::MalformedHeader`]：`keep` 为空
/// - [`Error::MalformedHeader`]：`root` 下找不到任何加密文件
///
/// 单个文件的失败不会中断遍历，记进 `failed`。
pub fn rekey_tree(
    root: &Path,
    unlock: &[Kek],
    keep: &[Kek],
    vault_salt: &[u8; 16],
    cipher: CipherId,
    others: crate::keyslot::OtherSlots,
) -> Result<RekeyReport> {
    let newcomer = crate::slotdir::SlotKind::Vault;
    let params = RekeyParams { vault_salt, cipher, rotate: false, others, newcomer };
    rekey_tree_with_progress(root, unlock, keep, params, None)
}

/// 进度回调：`(当前文件名, 第几个, 共几个, 该文件已处理字节, 该文件总字节)`。
///
/// 带上文件内的字节进度而不只是「第 i / n 个」：轮换一个 4 GB 的视频要几十
/// 秒，只报文件序号的话进度条会长时间停在同一格，用户无从判断是在跑还是
/// 卡死了。改密码时字节进度恒为 (0, 0)，调用方据此只显示文件序号即可。
pub type RekeyProgressFn<'a> = &'a mut dyn FnMut(&str, usize, usize, u64, u64);

/// 改写整棵树的钥匙时要一起传的那几项。
///
/// 打成结构体而不是继续加形参：到第 8 个参数时，调用点已经是一串
/// &salt, cipher, false, Carry, None —— 读的人根本分不出谁是谁，
/// 而把 rotate 和 others 的位置写反不会编译报错，只会静默改变语义。
#[derive(Debug, Clone, Copy)]
pub struct RekeyParams<'a> {
    /// vault 级 salt。
    pub vault_salt: &'a [u8; 16],
    /// AEAD 算法。
    pub cipher: CipherId,
    /// 是否连载荷一起重写（轮换文件密钥）。
    pub rotate: bool,
    /// 认不出来的槽位怎么处理：只有 remove 该用 Discard。
    pub others: crate::keyslot::OtherSlots,
    /// 新加的钥匙是什么类型，记进可管理模式的槽位目录。
    ///
    /// 恢复码若记成日常密码，之后「用恢复码重设密码」会把它当成旧密码清掉。
    pub newcomer: crate::slotdir::SlotKind,
}

/// 同 [`rekey_tree`]，另外支持轮换文件密钥与进度上报。
///
/// # `rotate` 的代价
///
/// `false` 时只重建每个文件 384 字节的 slot 区，一棵几万文件的树也是秒级。
/// `true` 时要把每个文件的载荷完整读一遍、用新 FEK 写一遍，耗时与总数据量
/// 成正比——几十 GB 的树要跑很久。
///
/// # 为什么轮换值得做
///
/// 改密码只换外层包裹，FEK 没变：**攻击者手里若有旧文件副本，仍能用旧密码
/// 打开那个副本**。只有换掉 FEK 并重写载荷，才能让旧密码与这份数据彻底
/// 无关（已经流出去的副本仍是独立密文，本操作对它无能为力——它永远可以
/// 被旧密码打开，这一点必须让用户知道）。
///
/// # 中途失败不会毁数据
///
/// 每个文件各自 `write_atomic`，所以任一时刻每个文件要么是完整的旧密文、
/// 要么是完整的新密文，不存在写坏一半的文件。若同时换了密码，部分失败会
/// 留下「一半新密码、一半旧密码」——报告里如实列出是哪些，两个密码都提供
/// 就能重跑补齐。
pub fn rekey_tree_with_progress(
    root: &Path,
    unlock: &[Kek],
    keep: &[Kek],
    params: RekeyParams<'_>,
    mut progress: Option<RekeyProgressFn<'_>>,
) -> Result<RekeyReport> {
    let RekeyParams { vault_salt, cipher, rotate, others, newcomer } = params;
    if keep.is_empty() {
        return Err(Error::MalformedHeader {
            reason: "refusing to leave files with zero key slots; they could never be opened again",
        });
    }
    // 先确认这确实是一棵密文树。不查的话，对一个普通目录执行会得到
    // 「0 个文件已改写」——看起来像成功，其实什么都没发生
    if find_any_file(root).is_none() {
        return Err(Error::MalformedHeader {
            reason: "no encrypted file found under the given directory",
        });
    }

    // DK 从边车里取。它是随机的、与密码无关——这带来一个很大的简化：
    // **换密码不再需要给目录改名**，只要用新的钥匙集合重写边车即可。
    //
    // 改造之前目录名密钥由 keks[0] 派生，换密码就得把整棵树的目录名全部
    // 重新加密、逐个改名；增量备份要重传全部目录项，用户回到文件管理器
    // 还会发现文件夹「不见了」。现在这些都不再发生
    let blob = std::fs::read(root.join(crate::dirsidecar::KEYS_SIDECAR))?;
    // 上次改到最后几个文件失败时，根目录的边车已经换成新钥匙了，所以也认 keep
    let either: Vec<Kek> = unlock.iter().chain(keep).map(Kek::duplicate).collect();
    let (dk, _) = crate::dirsidecar::open_sidecar(&blob, &either, vault_salt, cipher)?;
    let managed = crate::dirsidecar::is_managed(&blob);

    // 新钥匙要写进一个空槽时，先找一个**整棵树都空着**的下标。让每个文件各找
    // 各的，会让同一把钥匙在不同文件里占不同的槽，之后按下标删除就会删错人。
    // 放在动手之前：没有空槽要在改第一个文件之前就说
    let opens_root = |k: &Kek| {
        crate::dirsidecar::open_sidecar(&blob, &[k.duplicate()], vault_salt, cipher).is_ok()
    };
    let slot = if managed && !rotate && keep.iter().any(&opens_root) && !keep.iter().all(&opens_root)
    {
        Some(common_free_slot(root, unlock, vault_salt, cipher, others)?)
    } else {
        None
    };

    let mut rep = RekeyReport { payload_rewritten: rotate, ..RekeyReport::default() };
    // 只有轮换才值得先数一遍：改密码是秒级的，为了显示「第 i / n 个」
    // 多遍历一次目录反而占了操作本身可观的比例
    let total = if rotate { count_files(root) } else { 0 };
    let mut ctx = RekeyCtx {
        unlock,
        keep,
        dk: &dk,
        vault_salt,
        cipher,
        others,
        newcomer: crate::keyslot::Newcomer { kind: newcomer, slot },
        managed,
        rotate,
        total,
        done: 0,
    };
    rekey_into(root, &mut ctx, &mut progress, &mut rep);

    // 根目录的边车也要重写——rekey_into 只处理子目录
    if let Err(e) = rewrite_keys_sidecar(root, &ctx) {
        rep.failed.push((root.to_path_buf(), e.to_string()));
    }

    // 目录名不变，所以 root 原样返回。调用方手里的路径依然有效
    rep.root = root.to_path_buf();
    Ok(rep)
}

/// 为树中每个文件和每个目录设置相同的公钥访问，部分失败明确列在报告中。
/// 不跟随符号链接、不碰普通文件；任一子目录单独复制出去也必须保留授权。
#[allow(clippy::too_many_arguments)]
pub fn rewrite_tree_public_keys(
    root: &Path, keks: &[Kek], private_keys: &[crate::asymmetric::PrivateKey], keys: &[crate::asymmetric::PublicKey],
    vault_salt: &[u8; 16], cipher: CipherId, argon2: crate::crypto::Argon2Params,
) -> Result<RekeyReport> {
    crate::asymmetric::validate_public_keys(keys)?;
    let blob = std::fs::read(root.join(crate::dirsidecar::KEYS_SIDECAR))?;
    // 写之前先验证根访问，错误私钥不能产生部分改写。
    crate::dirsidecar::open_sidecar_with_keys(&blob, keks, private_keys, vault_salt, cipher)?;
    if keys.is_empty() { crate::dirsidecar::open_sidecar_at(&blob, keks, vault_salt, cipher)?; }
    let mut report = RekeyReport { root: root.to_path_buf(), ..RekeyReport::default() };
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let sidecar = dir.join(crate::dirsidecar::KEYS_SIDECAR);
        let result = (|| -> Result<()> {
            let old = std::fs::read(&sidecar)?;
            let new = crate::dirsidecar::rewrite_sidecar_public_keys(&old, keks, private_keys, keys, vault_salt, cipher, argon2)?;
            crate::fsatomic::write_atomic(&sidecar, &new)
        })();
        if let Err(error) = result { report.failed.push((sidecar, error.to_string())); }
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(error) => { report.failed.push((dir, error.to_string())); continue; }
        };
        for entry in rd {
            let entry = match entry { Ok(e) => e, Err(error) => { report.failed.push((dir.clone(), error.to_string())); continue; } };
            let path = entry.path();
            let ty = match entry.file_type() { Ok(ty) => ty, Err(error) => { report.failed.push((path, error.to_string())); continue; } };
            if ty.is_symlink() { continue; }
            if ty.is_dir() {
                if path.join(crate::dirsidecar::KEYS_SIDECAR).is_file() { stack.push(path); }
            } else if ty.is_file() && path.extension().is_some_and(|ext| ext == "omy") {
                match crate::file::rewrite_key_access_file(&path, keks, private_keys, keys) {
                    Ok(()) => report.changed = report.changed.saturating_add(1),
                    Err(error) => report.failed.push((path, error.to_string())),
                }
            }
        }
    }
    Ok(report)
}

/// 动手改密码之前，确认给的密码确实属于这棵树。
///
/// 只拿一个样本文件验是不够的：上次改到一半被打断的树里，样本可能已经换成了新
/// 密码，正确的旧密码会被判成错的，用户就没有办法把剩下的补完。根目录的边车最后
/// 才改，所以先问它；`next` 打得开根目录则说明上次已经走到最后，只差几个文件。
///
/// # Errors
///
/// 都打不开时返回 [`Error::NoMatchingSlot`]。
pub fn verify_tree_password(
    root: &Path,
    current: &Kek,
    next: Option<&Kek>,
    vault_salt: &[u8; 16],
    cipher: CipherId,
) -> Result<()> {
    let blob = std::fs::read(root.join(crate::dirsidecar::KEYS_SIDECAR)).ok();
    let opens_root = |k: &Kek| {
        blob.as_deref().is_some_and(|b| {
            crate::dirsidecar::open_sidecar(b, &[k.duplicate()], vault_salt, cipher).is_ok()
        })
    };
    let opens_sample = || {
        find_any_file(root)
            .and_then(|p| crate::scan::read_header_area(&p).ok())
            .is_some_and(|head| crate::file::open(&head, &[current.duplicate()]).is_ok())
    };
    if opens_root(current) || next.is_some_and(opens_root) || opens_sample() {
        Ok(())
    } else {
        Err(Error::NoMatchingSlot)
    }
}

/// 只对给定的这些文件改密码，不碰目录名，也不遍历整棵树。
///
/// 用于重试上一次 [`rekey_tree_with_progress`] 报告里失败的那些文件。
///
/// # 为什么不重走整棵树
///
/// 上一次已经改好的文件现在用**新**密码，重走时拿旧密码去开必然失败，于是
/// 报告里会多出一堆假失败——用户分不清哪些是真问题。而且目录名在第一次
/// 就已经改完了，再改一次等于把整棵树的名字又换一遍。
///
/// # 参数
///
/// `files` 是绝对路径（报告里返回的就是绝对路径）。不接受相对路径：
/// 相对于谁很容易搞错，而调用方手里本来就有绝对路径。
///
/// `newcomer` 是新钥匙在槽位目录里记成什么类型，记错的话用户分不出哪个槽是谁。
///
/// # Errors
///
/// `keep` 为空时拒绝：那会留下永远打不开的文件。
pub fn retry_files(
    files: &[PathBuf],
    unlock: &[Kek],
    keep: &[Kek],
    rotate: bool,
    others: crate::keyslot::OtherSlots,
    newcomer: crate::slotdir::SlotKind,
    mut progress: Option<RekeyProgressFn<'_>>,
) -> Result<RekeyReport> {
    if keep.is_empty() {
        return Err(Error::MalformedHeader {
            reason: "refusing to leave files with zero key slots; they could never be opened again",
        });
    }
    let mut rep = RekeyReport { payload_rewritten: rotate, ..RekeyReport::default() };
    let total = files.len();
    for (i, path) in files.iter().enumerate() {
        let idx = i.saturating_add(1);
        let shown =
            path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let mut on_bytes = |done: u64, bytes: u64| {
            if let Some(cb) = progress.as_deref_mut() {
                cb(&shown, idx, total, done, bytes);
            }
        };
        let newcomer = crate::keyslot::Newcomer { kind: newcomer, slot: None };
        let done = rekey_one(path, unlock, keep, rotate, others, newcomer, &mut on_bytes);
        rep.record(path, done);
    }
    // 没改目录名，所以根路径无从得知也无需变化。留空表示「路径没变」，
    // 调用方不该拿它去刷新界面
    Ok(rep)
}

/// 递归改写一层：先文件，再子目录名。
///
/// # 目录名必须一起改
///
/// 目录名由 `DirnameKey::derive(keep[0], vault_salt)` 加密，KEK 一换密钥就
/// 变了。只改文件的话会留下一个**两个密码都用不了**的状态：新密码开得了
/// 文件却解不开目录名（进不去），旧密码解得开目录名却开不了文件。这比
/// 「不能改密码」糟得多，所以两者必须在同一个操作里完成。
///
/// # 为什么自底向上
///
/// 先递归进子目录处理完，回来再重命名它。反过来做的话，重命名之后手里的
/// 路径就失效了，后续遍历会找不到文件。
/// 遍历时共享的那一组参数。
///
/// 打成一个结构体而不是继续加形参：递归函数已经有 8 个参数了，再加轮换
/// 开关、文件总数和进度回调会到 11 个，调用点根本读不出谁是谁。
struct RekeyCtx<'a> {
    unlock: &'a [Kek],
    keep: &'a [Kek],
    /// 整棵树共用的目录密钥。改写钥匙集合时它保持不变——
    /// 这正是「换密码不用改目录名」的原因
    dk: &'a crate::dirsidecar::DirKey,
    vault_salt: &'a [u8; 16],
    cipher: CipherId,
    /// 认不出来的槽位怎么处理。
    ///
    /// 文件槽位与边车必须跟随**同一个**策略。写死 Carry 的后果实测过：
    /// remove 承诺作废其它密码，实际第二个密码照样能解开整棵树——
    /// 用户以为撤销了访问权，实际没有。
    others: crate::keyslot::OtherSlots,
    /// 新钥匙的类型与槽位。
    newcomer: crate::keyslot::Newcomer,
    /// 这棵树是不是可管理模式。
    managed: bool,
    rotate: bool,
    /// 待处理的密文文件总数，用于「第 i / n 个」。
    total: usize,
    /// 已处理到第几个。
    done: usize,
}

fn rekey_into(
    dir: &Path,
    ctx: &mut RekeyCtx<'_>,
    progress: &mut Option<RekeyProgressFn<'_>>,
    rep: &mut RekeyReport,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        rep.failed.push((dir.to_path_buf(), String::from("read_dir failed")));
        return;
    };
    let mut subdirs = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            subdirs.push(p);
            continue;
        }
        // 只处理真正的密文文件。边车 `.omy-name` 的扩展名不是 `omy`，
        // 与 find_any_file 用同一条判据
        if !p.extension().is_some_and(|x| x == "omy") {
            continue;
        }
        ctx.done = ctx.done.saturating_add(1);
        let idx = ctx.done;
        let total = ctx.total;
        // 磁盘名而不是解出来的原名：这一步还没解密，为了显示一个名字去解
        // 整个文件头没有道理，何况用户在列表里看到的本来也是这个
        let shown = p.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let mut on_bytes = |done: u64, bytes_total: u64| {
            if let Some(cb) = progress.as_deref_mut() {
                cb(&shown, idx, total, done, bytes_total);
            }
        };
        let done = rekey_one(
            &p, ctx.unlock, ctx.keep, ctx.rotate, ctx.others, ctx.newcomer, &mut on_bytes,
        );
        rep.record(&p, done);
    }
    // 自底向上：先把子目录内部处理完，再重写它自己的边车。
    //
    // 不再需要改名——DK 不变，目录名密文照旧有效。只有「谁能解开 DK」
    // 这件事变了，而那全部写在边车里
    for sub in subdirs {
        rekey_into(&sub, ctx, progress, rep);
        // 不是我们加密的目录就跳过：没有边车可写，也不该凭空造一个
        if !crate::dirname::looks_encrypted(
            &sub.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
        ) {
            continue;
        }
        if let Err(e) = rewrite_keys_sidecar(&sub, ctx) {
            rep.failed.push((sub, e.to_string()));
        }
    }
}

/// 找一个在整棵树的边车与文件里都空着的槽位下标。
///
/// 取并集而不只看根目录的边车：旧版本改密码时会把边车里的恢复码弄丢，而文件里
/// 还留着。只看边车的话新钥匙会写进那个槽，把文件里的恢复码也盖掉。
///
/// # Errors
///
/// 没有这样的下标时返回 [`Error::TooManySlots`]。
fn common_free_slot(
    root: &Path,
    keks: &[Kek],
    vault_salt: &[u8; 16],
    cipher: CipherId,
    others: crate::keyslot::OtherSlots,
) -> Result<usize> {
    use crate::header::SLOT_COUNT;
    use crate::slotdir::{SlotDirectory, SlotKind};
    let mut busy = [false; SLOT_COUNT];
    let mut mark = |dir: &SlotDirectory, own: usize| {
        for (i, b) in busy.iter_mut().enumerate() {
            let kind = dir.get(i).map_or(SlotKind::Empty, |e| e.kind);
            *b |= i == own
                || match others {
                    crate::keyslot::OtherSlots::Carry => kind.is_occupied(),
                    // 这次操作会清掉的槽可以拿来用
                    crate::keyslot::OtherSlots::KeepRecovery => kind == SlotKind::Recovery,
                    crate::keyslot::OtherSlots::Discard => false,
                };
        }
    };
    visit_tree(root, &mut |p, is_dir| {
        // 打不开的跳过：真正改写时会报出来，这里只是选下标
        if is_dir {
            if let Ok(info) = tree_slots(p, keks, vault_salt, cipher)
                && let Some(d) = &info.directory
            {
                mark(d, info.current);
            }
        } else if let Ok(head) = crate::scan::read_header_area(p)
            && let Ok(opened) = crate::file::open(&head, keks)
            && let Ok(d) = opened.slot_directory()
        {
            mark(&d, usize::from(opened.slot_index));
        }
    });
    busy.iter()
        .position(|b| !b)
        .ok_or(Error::TooManySlots { got: SLOT_COUNT.saturating_add(1), max: SLOT_COUNT })
}

/// 逐个走过一棵密文树里的目录（含根）与 `.omy` 文件。第二个参数表示是不是目录。
fn visit_tree(root: &Path, f: &mut dyn FnMut(&Path, bool)) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        f(&dir, true);
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "omy") {
                f(&p, false);
            }
        }
    }
}

/// 数一棵树里有多少个密文文件。
///
/// 轮换前先数一遍才能显示「第 i / n 个」。多走一次目录遍历的代价远小于
/// 轮换本身（那要把每个文件的载荷读写一遍），而没有总数的进度条只能转圈，
/// 用户无从判断还要等多久。
fn count_files(dir: &Path) -> usize {
    let mut n: usize = 0;
    visit_tree(dir, &mut |_, is_dir| {
        if !is_dir {
            n = n.saturating_add(1);
        }
    });
    n
}

/// 单个文件的改写结果。
enum Rekeyed {
    Done { written: u64, may_have_evicted: bool },
    /// 只有要保留的钥匙打得开，说明上一次已经改过它。
    Already,
}

/// 改写单个文件。错误转成字符串，好让调用方逐个展示。
fn rekey_one(
    path: &Path,
    unlock: &[Kek],
    keep: &[Kek],
    rotate: bool,
    others: crate::keyslot::OtherSlots,
    newcomer: crate::keyslot::Newcomer,
    on_bytes: &mut dyn FnMut(u64, u64),
) -> core::result::Result<Rekeyed, String> {
    let head = crate::scan::read_header_area(path).map_err(|e| format!("read: {e}"))?;
    let opens = |k: &Kek| crate::file::open(&head, &[k.duplicate()]).is_ok();
    // 上次改到一半被打断的树里，这个文件已经换成新钥匙了。算失败的话用户会
    // 拿到一堆假失败，也就没有办法把剩下的补完
    if !unlock.iter().any(opens) && keep.iter().all(opens) {
        return Ok(Rekeyed::Already);
    }
    if rotate {
        let out = crate::reencrypt::rotate_file(path, unlock, keep, Some(on_bytes))
            .map_err(|e| e.to_string())?;
        return Ok(Rekeyed::Done { written: out.plaintext_size, may_have_evicted: false });
    }
    // 策略由调用方决定：add / change 用 Carry 保住认不出来的槽位
    // （典型是恢复码），只有 remove 用 Discard 清场
    crate::keyslot::rewrite_slots_file(path, unlock, keep, others, newcomer)
        .map(|out| Rekeyed::Done { written: 0, may_have_evicted: out.may_have_evicted })
        .map_err(|e| e.to_string())
}

/// 16 字节转小写十六进制。
fn hex16(b: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for byte in b {
        // 手写而不用 format! 循环：这在每个文件上都要跑一次
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let hi = usize::from(byte >> 4);
        let lo = usize::from(byte & 0x0F);
        s.push(char::from(*HEX.get(hi).unwrap_or(&b'0')));
        s.push(char::from(*HEX.get(lo).unwrap_or(&b'0')));
    }
    s
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::indexing_slicing, reason = "测试里用断言即可")]
mod tests {
    use super::*;
    use crate::crypto::Argon2Params;
    use crate::header::FixedHeader;

    /// 造一棵小树并加密，返回 (工作目录, 密文根, salt, cipher)。
    ///
    /// cipher 一并返回而不是让调用方硬写常量：写错的话目录名会用错算法
    /// 解密、报 content hash mismatch，看起来像「加密坏了」这种严重缺陷。
    fn tree_fixture(tag: &str) -> (PathBuf, PathBuf, [u8; 16], CipherId) {
        let root = std::env::temp_dir().join(format!("omy-rekey-{tag}"));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.txt"), b"AAA").unwrap();
        std::fs::write(src.join("sub/b.txt"), b"BBB").unwrap();

        let salt = [7u8; 16];
        let kek = Kek::from_password(b"old", &salt, Argon2Params::TEST_WEAK).unwrap();
        let out = root.join("enc");
        std::fs::create_dir_all(&out).unwrap();
        let opts = crate::file::EncryptOptions::default();
        let rep = encrypt_tree(&src, &out, &[kek], &salt, &opts, None).unwrap();
        (root, rep.root, salt, opts.cipher)
    }

    fn kek_of(pw: &[u8], salt: &[u8; 16]) -> Kek {
        Kek::from_password(pw, salt, Argon2Params::TEST_WEAK).unwrap()
    }

    #[test]
    fn media_extras_are_written_per_file_not_shared() {
        // 回调返回的缩略图必须写进**对应那个文件**。
        //
        // 不这样会怎样：早先树形模式只设了 filename，其余字段沿用调用方
        // 传进来的那份 opts —— 那是整棵树共用的一份，于是要么全为空
        // （谁都没有缩略图），要么写进了上一个文件的缩略图（A 的图出现在
        // B 上）。后者尤其难查：界面能显示图，只是显示错了。
        let root = std::env::temp_dir().join("omy-media-cb");
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("one.bin"), b"1111").unwrap();
        std::fs::write(src.join("two.bin"), b"2222").unwrap();

        let salt = [9u8; 16];
        let kek = kek_of(b"pw", &salt);
        let out = root.join("enc");
        std::fs::create_dir_all(&out).unwrap();
        let opts = crate::file::EncryptOptions::default();

        // 每个文件给一份**内容不同**的假缩略图，内容由文件名决定。
        // 若实现把它们串了，下面按名字取回时就会对不上。
        let mut seen = Vec::new();
        let mut cb = |_data: &[u8], name: &str| {
            seen.push(name.to_owned());
            let thumb = format!("thumb-of-{name}").into_bytes();
            let meta = format!("{{\"name\":\"{name}\"}}").into_bytes();
            (Some(thumb), Some(meta), None)
        };
        let rep = encrypt_tree_with_media(
            &src,
            &out,
            &[kek.duplicate()],
            &salt,
            &opts,
            None,
            Some(&mut cb),
        )
        .unwrap();
        assert_eq!(rep.files, 2);
        seen.sort();
        assert_eq!(seen, vec!["one.bin", "two.bin"], "回调应当每个文件各调一次");

        // 逐个解开，核对缩略图与文件名是否配套
        let mut checked = 0;
        for p in all_files(&rep.root) {
            let data = std::fs::read(&p).unwrap();
            let opened = crate::file::open(&data, &[kek.duplicate()]).unwrap();
            let name = opened.filename().unwrap();
            let thumb = opened.thumbnail().unwrap();
            assert_eq!(
                thumb,
                format!("thumb-of-{name}").into_bytes(),
                "{name} 拿到的是别人的缩略图"
            );
            let meta = opened.media_meta().unwrap();
            assert_eq!(meta, format!("{{\"name\":\"{name}\"}}").into_bytes());
            checked += 1;
        }
        assert_eq!(checked, 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn encrypt_tree_without_media_writes_no_thumbnail() {
        // 不传回调时不该凭空造出缩略图。这条守住「回调是唯一来源」，
        // 顺带保证不传回调的调用方（老代码）行为不变。
        let root = std::env::temp_dir().join("omy-media-none");
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.bin"), b"AAAA").unwrap();

        let salt = [11u8; 16];
        let kek = kek_of(b"pw", &salt);
        let out = root.join("enc");
        std::fs::create_dir_all(&out).unwrap();
        let opts = crate::file::EncryptOptions::default();
        let rep = encrypt_tree(&src, &out, &[kek.duplicate()], &salt, &opts, None).unwrap();

        for p in all_files(&rep.root) {
            let data = std::fs::read(&p).unwrap();
            let opened = crate::file::open(&data, &[kek.duplicate()]).unwrap();
            assert!(!opened.has_thumbnail(), "没传回调却有缩略图");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rekey_tree_changes_every_file_and_old_password_stops_working() {
        let (root, enc_root, salt, cipher) = tree_fixture("change");
        let old = kek_of(b"old", &salt);
        let new = kek_of(b"new", &salt);

        let rep =
            rekey_tree(&enc_root, &[old.duplicate()], &[new.duplicate()], &salt, cipher, crate::keyslot::OtherSlots::Carry).unwrap();
        assert_eq!(rep.changed, 2, "两个文件都该改到；漏掉深层文件是最可能的缺陷");
        assert!(rep.is_complete(), "失败项: {:?}", rep.failed);
        // 目录名现在由随机 DK 加密，与密码无关——换密码不再改名。
        // 这比旧行为好：用户回到文件管理器不会发现文件夹「不见了」，
        // 增量备份也不用重传全部目录项
        assert_eq!(rep.root, enc_root, "换密码不该改目录名");
        assert!(rep.root.is_dir(), "根路径应当仍然有效");
        let enc_root = rep.root.clone();

        // 正面：新密码能打开每一个文件
        let mut checked = 0;
        for f in all_files(&enc_root) {
            let data = std::fs::read(&f).unwrap();
            let opened = crate::file::open(&data, &[new.duplicate()]).unwrap();
            // 取出原文件名：能解出来就说明 FEK 是对的（文件名用 FEK 加密）
            assert!(opened.filename().unwrap().ends_with(".txt"));
            checked += 1;
            // 反证：旧密码必须打不开了，否则「改密码」根本没生效
            assert!(
                crate::file::open(&data, &[old.duplicate()]).is_err(),
                "旧密码仍能打开 {f:?}——改密码没生效，而用户以为已经换了"
            );
        }
        assert_eq!(checked, 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rekey_tree_keeps_payload_byte_identical() {
        // 改密码只该动 384 字节 slot 区 + 32 字节 MAC。若实现退化成
        // 「解密后重新加密」，载荷和 file_uuid 都会变——对增量备份来说
        // 整棵树都要重传，而且大文件会慢几个数量级
        let (root, enc_root, salt, cipher) = tree_fixture("payload");
        // 按**磁盘文件名**索引而不是完整路径：目录名会随改密码变化，
        // 完整路径在 rekey 之后就失效了。文件名是随机 uuid，不会变
        let before: std::collections::BTreeMap<String, Vec<u8>> = all_files(&enc_root)
            .into_iter()
            .map(|p| {
                let d = std::fs::read(&p).unwrap();
                (p.file_name().unwrap().to_string_lossy().into_owned(), d)
            })
            .collect();

        let old = kek_of(b"old", &salt);
        let new = kek_of(b"new", &salt);
        let rep = rekey_tree(&enc_root, &[old], &[new], &salt, cipher, crate::keyslot::OtherSlots::Carry).unwrap();

        for p in all_files(&rep.root) {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            let old_bytes = before.get(&name).expect("改密码后出现了新文件名——uuid 不该变");
            let new_bytes = std::fs::read(&p).unwrap();
            assert_eq!(old_bytes.len(), new_bytes.len(), "长度变了：{p:?}");
            let old_bytes = old_bytes.clone();
            // 头部固定区 + slot 区 + MAC 之后的部分必须逐字节相同。
            // 用 header_len 定位载荷起点，不靠硬编码偏移
            let h = FixedHeader::parse(&new_bytes).unwrap();
            let start = h.header_len as usize;
            assert_eq!(
                &old_bytes[start..],
                &new_bytes[start..],
                "载荷被改写了：{p:?}——说明退化成了解密后重新加密"
            );
            // file_uuid 也必须不变
            let h0 = FixedHeader::parse(&old_bytes).unwrap();
            assert_eq!(h0.file_uuid, h.file_uuid, "file_uuid 变了：{p:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rekey_tree_refuses_empty_keep() {
        // keep 为空会留下永远打不开的文件，等同于销毁数据
        let (root, enc_root, salt, cipher) = tree_fixture("empty");
        let old = kek_of(b"old", &salt);
        assert!(rekey_tree(&enc_root, &[old], &[], &salt, cipher, crate::keyslot::OtherSlots::Carry).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rekey_tree_rejects_a_plain_directory() {
        // 对普通目录执行必须报错，不能返回「0 个已改写」——那看着像成功，
        // 而用户其实选错了目录
        let root = std::env::temp_dir().join("omy-rekey-plain");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("x.txt"), b"not encrypted").unwrap();
        let salt = [7u8; 16];
        let k = kek_of(b"pw", &salt);
        assert!(
            rekey_tree(&root, &[k.duplicate()], &[k], &salt, CipherId::ChaCha20Poly1305, crate::keyslot::OtherSlots::Carry)
                .is_err(),
            "对普通目录应当报错，而不是静默返回 0 个已改写"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rekey_tree_rejects_a_wrong_password_without_touching_anything() {
        // 密码不对时整体拒绝，且磁盘一字节不动。
        //
        // 行为在改用两层目录名结构后变了：以前是逐个文件试、报 N 条
        // 失败；现在开头读边车就失败，直接返回 Err。后者更好——用户
        // 拿到的是一句明确的「打不开这棵树」，而不是一串让他分不清
        // 「密码不对」还是「文件坏了」的逐文件失败。
        //
        // 不变的是那条核心断言：磁盘上一字节都不能动。写坏了才报错的
        // 实现会让用户既没改成密码、又丢了文件
        let (root, enc_root, salt, cipher) = tree_fixture("wrongpw");
        let before: Vec<Vec<u8>> =
            all_files(&enc_root).iter().map(|p| std::fs::read(p).unwrap()).collect();

        let bad = kek_of(b"bad", &salt);
        let new = kek_of(b"new", &salt);
        let r = rekey_tree(&enc_root, &[bad], &[new], &salt, cipher, crate::keyslot::OtherSlots::Carry);
        assert!(r.is_err(), "密码不对必须整体拒绝，而不是部分成功");

        let after: Vec<Vec<u8>> =
            all_files(&enc_root).iter().map(|p| std::fs::read(p).unwrap()).collect();
        assert_eq!(before, after, "密码不对却动了文件");
        assert!(enc_root.is_dir(), "密码不对却动了根目录");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tree_remove_really_voids_the_other_passwords() {
        // remove 承诺「只保留当前密码」。这条守着它真的兑现了。
        //
        // 不这样会怎样：实测过一个版本，rekey_tree 内部对文件槽位和
        // 边车都写死 Carry，于是第二个密码照样能解开整棵树——用户以为
        // 撤销了某人的访问权，实际没有。这是安全事故级的缺陷，而当时
        // 没有任何测试守着它，是靠临时探针偶然发现的。
        let (root, enc_root, salt, cipher) = tree_fixture("rmvoid");
        let keep_me = kek_of(b"old", &salt);
        let to_void = kek_of(b"second", &salt);

        // 先把第二个密码加上，并自证它真的能用——否则下面的断言
        // 可能只是因为它从来没生效过
        let added = rekey_tree(
            &enc_root,
            &[keep_me.duplicate()],
            &[keep_me.duplicate(), to_void.duplicate()],
            &salt,
            cipher,
            crate::keyslot::OtherSlots::Carry,
        )
        .unwrap();
        assert!(added.is_complete(), "{:?}", added.failed);
        let probe = root.join("probe-before");
        std::fs::create_dir_all(&probe).unwrap();
        assert!(
            decrypt_tree(&added.root, &probe, &[to_void.duplicate()], &salt, cipher, None)
                .is_ok(),
            "第二个密码一开始就该能解开整棵树，否则这条测试证明不了什么"
        );

        // remove：只保留第一个密码
        let removed = rekey_tree(
            &added.root,
            &[keep_me.duplicate()],
            &[keep_me.duplicate()],
            &salt,
            cipher,
            crate::keyslot::OtherSlots::Discard,
        )
        .unwrap();
        assert!(removed.is_complete(), "{:?}", removed.failed);

        // 保留的那个还能用
        let after_keep = root.join("after-keep");
        std::fs::create_dir_all(&after_keep).unwrap();
        assert!(
            decrypt_tree(&removed.root, &after_keep, &[keep_me], &salt, cipher, None).is_ok(),
            "remove 把该保留的密码也弄丢了"
        );

        // 被移除的那个必须两层都失效：文件打不开，整棵树也解不开。
        // 只查其中一层是不够的——缺陷正是「文件层清了、目录名层没清」
        // 这种半残状态
        for f in all_files(&removed.root) {
            let data = std::fs::read(&f).unwrap();
            assert!(
                crate::file::open(&data, &[to_void.duplicate()]).is_err(),
                "被移除的密码仍能打开文件 {f:?}"
            );
        }
        let after_void = root.join("after-void");
        std::fs::create_dir_all(&after_void).unwrap();
        assert!(
            decrypt_tree(&removed.root, &after_void, &[to_void], &salt, cipher, None).is_err(),
            "被移除的密码仍能解开整棵树——用户以为撤销了访问权，实际没有"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rekey_tree_can_add_a_second_password_keeping_the_first() {
        // add 的语义：两个密码都能开。最容易犯的错是新密码把原密码挤掉
        let (root, enc_root, salt, cipher) = tree_fixture("add");
        let old = kek_of(b"old", &salt);
        let extra = kek_of(b"extra", &salt);
        let rep = rekey_tree(
            &enc_root,
            &[old.duplicate()],
            &[old.duplicate(), extra.duplicate()],
            &salt,
            cipher,
            crate::keyslot::OtherSlots::Carry,
        )
        .unwrap();
        assert!(rep.is_complete(), "{:?}", rep.failed);
        // add 保留了原密码作为第一个 KEK，所以目录名密钥不变、根路径不变。
        // 这是 add 与 change 的一个可观察差别
        assert_eq!(rep.root, enc_root, "根目录名任何时候都不该变");

        for f in all_files(&enc_root) {
            let data = std::fs::read(&f).unwrap();
            assert!(crate::file::open(&data, &[old.duplicate()]).is_ok(), "原密码被挤掉了");
            assert!(crate::file::open(&data, &[extra.duplicate()]).is_ok(), "新密码不生效");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 造一棵树并让其中一个文件写入失败，返回 (root, 报告, 两个 KEK, cipher)。
    ///
    /// 用「设为只读」制造失败而不是塞垃圾文件：只读文件 open 成功、写回失败，
    /// 正是真实场景（被别的程序占用、权限不对）走的那条路径。塞垃圾文件走的
    /// 是 open 失败，测不到「改到一半」的状态。
    ///
    /// 只在 Windows 上编译：POSIX 的写入权限看的是**目录**，只读文件照样能被
    /// rename 覆盖，所以这个手法在那里造不出失败。与其写一段在 Unix 上静默
    /// 失效的测试，不如明确限定平台
    #[cfg(windows)]
    fn partial_failure_fixture(tag: &str) -> (PathBuf, RekeyReport, Kek, Kek, CipherId) {
        let (root, enc_root, salt, cipher) = tree_fixture(tag);
        let old = kek_of(b"old", &salt);
        let new = kek_of(b"new", &salt);

        let victim = all_files(&enc_root).into_iter().next().expect("树里应当有文件");
        let mut perm = std::fs::metadata(&victim).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&victim, perm).unwrap();

        let rep =
            rekey_tree(&enc_root, &[old.duplicate()], &[new.duplicate()], &salt, cipher, crate::keyslot::OtherSlots::Carry).unwrap();

        // 解除只读，让调用方可以接着测重试。
        // clippy 提醒 set_readonly(false) 在 Unix 上等于全局可写——这里整个
        // fixture 已经限定 windows，不存在那个问题
        for (p, _) in &rep.failed {
            if let Ok(md) = std::fs::metadata(p) {
                #[expect(
                    clippy::permissions_set_readonly_false,
                    reason = "仅 Windows 编译，不存在 Unix 上全局可写的问题"
                )]
                {
                    let mut perm = md.permissions();
                    perm.set_readonly(false);
                    let _ = std::fs::set_permissions(p, perm);
                }
            }
        }
        (root, rep, old, new, cipher)
    }

    #[test]
    #[cfg(windows)]
    fn partial_failure_reports_paths_that_still_exist() {
        // 修复前这里每一条 exists() 都是 false：失败是在改名之前记下的，
        // 之后父目录被逐层改名，路径全部指向不存在的位置。
        //
        // 不这样会怎样：CLI 把一串不存在的路径打印给用户，GUI 也没法按它
        // 重试——「重试」拿到的每个目标都是「文件不存在」
        let (root, rep, _old, _new, _cipher) = partial_failure_fixture("partpath");

        assert!(!rep.is_complete(), "只读文件应当导致部分失败");
        assert_eq!(rep.failed.len(), 1, "只有一个文件被设为只读：{:?}", rep.failed);
        // 两层结构下不再改名，所以失败路径天然不会失效。
        // 这条断言保留是为了记录：路径有效性现在是结构保证的，
        // 不再依赖「改完名记得回填路径」那段容易漏的逻辑
        assert_eq!(rep.dirs_renamed, 0, "不该再有改名发生");

        for (p, _) in &rep.failed {
            assert!(p.exists(), "报告里的失败路径不存在：{p:?}");
            // 而且必须落在改名后的新树里，不能是旧前缀
            assert!(
                p.starts_with(&rep.root),
                "失败路径不在报告返回的新根目录下：{p:?} 不以 {:?} 开头",
                rep.root
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(windows)]
    fn retry_files_finishes_the_job_without_touching_the_rest() {
        // 重试的完整闭环：只处理清单里的文件，处理完整棵树能用新密码解开。
        let (root, rep, old, new, cipher) = partial_failure_fixture("retryok");
        let salt = [7u8; 16];
        let before = rep.changed;
        let list: Vec<PathBuf> = rep.failed.iter().map(|(p, _)| p.clone()).collect();

        // 目录名不该再变一次：改名在第一次就完成了
        let names_before: Vec<String> = walk_dirs(&rep.root);

        let r2 = retry_files(&list, &[old.duplicate()], &[new.duplicate()], false, crate::keyslot::OtherSlots::Carry, crate::slotdir::SlotKind::Vault, None).unwrap();
        assert!(r2.is_complete(), "重试应当成功：{:?}", r2.failed);
        assert_eq!(r2.changed, list.len(), "改写数应当等于清单长度");

        assert_eq!(walk_dirs(&rep.root), names_before, "重试不该改动目录名");
        assert!(rep.root.exists(), "重试不该动根目录");

        // 最终判据：整棵树用新密码完整解开，内容一字不差
        let out = root.join("dec");
        std::fs::create_dir_all(&out).unwrap();
        let d = decrypt_tree(&rep.root, &out, &[new], &salt, cipher, None).unwrap();
        assert_eq!(
            d.files,
            before.saturating_add(r2.changed),
            "解出的文件数应当等于第一次改好的 + 重试补上的"
        );
        assert_eq!(std::fs::read(d.root.join("a.txt")).unwrap(), b"AAA");
        assert_eq!(std::fs::read(d.root.join("sub/b.txt")).unwrap(), b"BBB");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(windows)]
    fn retry_files_only_touches_the_listed_files() {
        // 反证：清单外的文件一个字节都不能动。
        //
        // 不测的话，一个「收到清单却仍然遍历整棵树」的实现照样能让上一条
        // 通过（它最终也能全部改好），但那会拿旧密码去开已经改成新密码的
        // 文件，产生一堆假失败，用户分不清哪些是真问题
        let (root, rep, old, new, cipher) = partial_failure_fixture("retryscope");
        let list: Vec<PathBuf> = rep.failed.iter().map(|(p, _)| p.clone()).collect();

        // 记下清单外每个文件的字节
        let others: Vec<(PathBuf, Vec<u8>)> = all_files(&rep.root)
            .into_iter()
            .filter(|p| !list.contains(p))
            .map(|p| {
                let b = std::fs::read(&p).unwrap();
                (p, b)
            })
            .collect();
        assert!(!others.is_empty(), "应当有清单外的文件");

        let r2 = retry_files(&list, &[old], &[new], false, crate::keyslot::OtherSlots::Carry, crate::slotdir::SlotKind::Vault, None).unwrap();
        assert!(r2.is_complete(), "{:?}", r2.failed);
        assert_eq!(r2.changed, list.len(), "改写数不该超过清单长度");

        for (p, was) in &others {
            assert_eq!(&std::fs::read(p).unwrap(), was, "动了清单外的文件：{p:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
        let _ = cipher;
    }

    #[test]
    fn an_interrupted_password_change_can_be_finished_by_running_it_again() {
        let (root, enc, salt, cipher) = tree_fixture("resume");
        let (old, new) = (kek_of(b"old", &salt), kek_of(b"new", &salt));
        // 模拟改到一半断电：只有一个文件换成了新密码，根目录的边车还没动
        let sample = find_any_file(&enc).unwrap();
        crate::keyslot::rewrite_slots_file(
            &sample, &[old.duplicate()], &[new.duplicate()],
            crate::keyslot::OtherSlots::Carry, crate::keyslot::Newcomer::PASSWORD,
        ).unwrap();

        // 不这样会怎样：样本恰好是改过的那个，正确的旧密码被判成「密码不对」
        verify_tree_password(&enc, &old, Some(&new), &salt, cipher).unwrap();
        assert!(verify_tree_password(&enc, &kek_of(b"typo", &salt), Some(&kek_of(b"new2", &salt)), &salt, cipher).is_err());

        let params = RekeyParams {
            vault_salt: &salt, cipher, rotate: false,
            others: crate::keyslot::OtherSlots::Carry, newcomer: crate::slotdir::SlotKind::Vault,
        };
        let rep = rekey_tree_with_progress(&enc, &[old], &[new.duplicate()], params, None).unwrap();
        assert!(rep.is_complete(), "改好的文件不该报成失败: {:?}", rep.failed);
        assert_eq!((rep.changed, rep.already), (1, 1));

        let out = root.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let d = decrypt_tree(&enc, &out, &[new], &salt, cipher, None).unwrap();
        assert_eq!(d.files, 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn retry_files_refuses_to_leave_a_file_unopenable() {
        // keep 为空会写出永远打不开的文件。空清单则应当直接成功（无事可做），
        // 不要为此报错——调用方可能在循环里无条件调用
        let empty: Vec<PathBuf> = Vec::new();
        let salt = [7u8; 16];
        let k = kek_of(b"x", &salt);
        assert!(retry_files(&empty, &[k.duplicate()], &[], false, crate::keyslot::OtherSlots::Carry, crate::slotdir::SlotKind::Vault, None).is_err());
        let rep = retry_files(&empty, &[k.duplicate()], &[k], false, crate::keyslot::OtherSlots::Carry, crate::slotdir::SlotKind::Vault, None).unwrap();
        assert_eq!(rep.changed, 0);
        assert!(rep.is_complete());
    }

    /// 列出一棵树里所有子目录的磁盘名（排序后），用于断言「没改名」。
    #[cfg(windows)]
    fn walk_dirs(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        fn rec(d: &Path, out: &mut Vec<String>) {
            let Ok(rd) = std::fs::read_dir(d) else { return };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    out.push(p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
                    rec(&p, out);
                }
            }
        }
        rec(root, &mut out);
        out.sort();
        out
    }

    #[test]
    fn find_any_file_skips_files_whose_header_does_not_parse() {
        // 树里混进一个坏 .omy 时，样本必须绕过它。
        //
        // 不这样会怎样：拿坏文件当样本 → peek_header 失败 → 整个操作报
        // 「文件已损坏」，而那棵树其余部分完好。更糟的是结果**随目录枚举
        // 顺序变化**：同一棵树同一条命令，两次运行给出不同的错误。实测
        // 遇到过，是最难查的一类不确定性
        let (root, enc_root, _salt, _cipher) = tree_fixture("skipbad");

        // 名字排在真密文之前，尽量让它被先枚举到
        let junk = enc_root.join("0000-broken.omy");
        std::fs::write(&junk, b"not an omy file at all").unwrap();

        let found = find_any_file(&enc_root).expect("应当仍能找到样本文件");
        assert_ne!(found, junk, "选中了头部解析不过的文件");
        // 自证选到的那个真的能解析，而不是碰巧躲开了坏文件
        let data = std::fs::read(&found).unwrap();
        assert!(
            crate::file::peek_header(&data).is_ok(),
            "选中的样本头部也解析不过：{found:?}"
        );

        // 全是坏文件时要退回那个坏文件，好让调用方报「已损坏」。
        // 返回 None 会被报成「这不是密文树」——可它确实是，只是文件坏了，
        // 把「坏了」说成「不是」会让用户往错的方向排查
        let only_bad = root.join("onlybad");
        std::fs::create_dir_all(&only_bad).unwrap();
        let bad_one = only_bad.join("x.omy");
        std::fs::write(&bad_one, b"garbage").unwrap();
        assert_eq!(find_any_file(&only_bad).as_deref(), Some(bad_one.as_path()));

        // 压根没有 .omy 才是 None：这时才该报「不是密文树」
        let empty = root.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::write(empty.join("readme.txt"), b"hi").unwrap();
        assert!(find_any_file(&empty).is_none(), "没有密文文件时应当返回 None");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rekey_tree_rotate_replaces_the_ciphertext_unlike_a_plain_rekey() {
        // 轮换与改密码的**唯一**可观察差别就是这个：载荷密文变没变。
        // 少了这条，一个「悄悄忽略 rotate 参数」的实现能通过其余所有断言
        let (root, enc_root, salt, cipher) = tree_fixture("rot");
        let old = kek_of(b"old", &salt);
        let new = kek_of(b"new", &salt);

        let before: std::collections::BTreeMap<String, Vec<u8>> = all_files(&enc_root)
            .into_iter()
            .map(|p| {
                let d = std::fs::read(&p).unwrap();
                (p.file_name().unwrap().to_string_lossy().into_owned(), d)
            })
            .collect();

        let rep = rekey_tree_with_progress(
            &enc_root,
            &[old.duplicate()],
            &[new.duplicate()],
            RekeyParams { vault_salt: &salt, cipher, rotate: true, others: crate::keyslot::OtherSlots::Carry, newcomer: crate::slotdir::SlotKind::Vault },
            None,
        )
        .unwrap();
        assert!(rep.is_complete(), "{:?}", rep.failed);
        assert!(rep.payload_rewritten, "报告里要标明换了文件密钥");
        assert!(rep.bytes_rewritten > 0, "重写的明文字节数不该是 0");

        // 轮换会换掉 file_uuid，所以磁盘名（uuid）也会变——按名字配不上，
        // 正好说明确实换了。逐字节比对全体内容：只要有一个文件的字节
        // 原封不动，就是没真的轮换
        let after: Vec<Vec<u8>> =
            all_files(&rep.root).iter().map(|p| std::fs::read(p).unwrap()).collect();
        assert_eq!(after.len(), before.len(), "文件数不该变");
        for bytes in &after {
            assert!(
                !before.values().any(|b| b == bytes),
                "有文件的密文一字节没变——rotate 没生效"
            );
        }

        // 换完还得能用：整棵树用新密码解得开，内容一致
        let out = root.join("dec");
        std::fs::create_dir_all(&out).unwrap();
        let d = decrypt_tree(&rep.root, &out, &[new], &salt, cipher, None).unwrap();
        assert_eq!(d.files, 2);
        assert_eq!(std::fs::read(d.root.join("a.txt")).unwrap(), b"AAA");
        assert_eq!(std::fs::read(d.root.join("sub/b.txt")).unwrap(), b"BBB");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rekey_tree_without_rotate_keeps_the_ciphertext() {
        // 反证。上一条若因为「所有路径都重写密文」而通过，这条会失败——
        // 改密码必须只动 slot 区，载荷一字节不改（否则增量备份要重传整份）
        //
        // 单独造 fixture 而不用 tree_fixture：那个写的是 3 字节明文，载荷
        // 密文才 23 字节，比对尾部时很容易倒着切进头部区——而头部本来就
        // 该变（slot 区重建了），于是断言必然失败，看着像产品缺陷
        const N: usize = 2000;
        let root = std::env::temp_dir().join("omy-rekey-norot");
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let body: Vec<u8> = (0..N).map(|i| (i % 251) as u8).collect();
        std::fs::write(src.join("big.bin"), &body).unwrap();
        let salt = [7u8; 16];
        let out = root.join("enc");
        std::fs::create_dir_all(&out).unwrap();
        let opts = crate::file::EncryptOptions::default();
        let cipher = opts.cipher;
        let old = kek_of(b"old", &salt);
        let new = kek_of(b"new", &salt);
        let enc_root =
            encrypt_tree(&src, &out, &[old.duplicate()], &salt, &opts, None).unwrap().root;

        let before: std::collections::BTreeMap<String, Vec<u8>> = all_files(&enc_root)
            .into_iter()
            .map(|p| {
                let d = std::fs::read(&p).unwrap();
                (p.file_name().unwrap().to_string_lossy().into_owned(), d)
            })
            .collect();
        assert_eq!(before.len(), 1);

        let rep =
            rekey_tree_with_progress(&enc_root, &[old], &[new], RekeyParams { vault_salt: &salt, cipher, rotate: false, others: crate::keyslot::OtherSlots::Carry, newcomer: crate::slotdir::SlotKind::Vault }, None)
                .unwrap();
        assert!(!rep.payload_rewritten);
        assert_eq!(rep.bytes_rewritten, 0, "没轮换就不该报重写字节数");

        for p in all_files(&rep.root) {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            // 磁盘名就是 file_uuid：改密码不换它，所以按名字一定配得上。
            // 配不上说明 file_uuid 变了，那正是我们要防的
            let old_bytes = before.get(&name).expect("改密码不该换掉磁盘名（file_uuid）");
            let new_bytes = std::fs::read(&p).unwrap();
            assert_eq!(old_bytes.len(), new_bytes.len(), "长度变了：{p:?}");
            // 载荷在文件末尾，长度是明文 + AEAD tag。往回取这么多一定落在
            // 载荷内，不会切进会变的头部区
            let tail = old_bytes.len().saturating_sub(N);
            assert_eq!(&old_bytes[tail..], &new_bytes[tail..], "载荷变了：{p:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rekey_tree_rotate_reports_progress_for_every_file() {
        // 进度回调是 GUI 进度条的唯一数据来源。不测的话，一个「压根不调
        // 回调」的实现完全无声——界面上表现为进度条一直停在 0
        let (root, enc_root, salt, cipher) = tree_fixture("prog");
        let old = kek_of(b"old", &salt);

        let mut seen: Vec<(String, usize, usize)> = Vec::new();
        let mut max_ratio = 0.0f64;
        let mut cb = |name: &str, idx: usize, total: usize, done: u64, bytes: u64| {
            let key = (name.to_owned(), idx, total);
            if !seen.contains(&key) {
                seen.push(key);
            }
            if bytes > 0 {
                #[expect(clippy::cast_precision_loss, reason = "测试里比个比例够用")]
                let r = done as f64 / bytes as f64;
                if r > max_ratio {
                    max_ratio = r;
                }
            }
        };
        let rep = rekey_tree_with_progress(
            &enc_root,
            &[old.duplicate()],
            &[old],
            RekeyParams { vault_salt: &salt, cipher, rotate: true, others: crate::keyslot::OtherSlots::Carry, newcomer: crate::slotdir::SlotKind::Vault },
            Some(&mut cb),
        )
        .unwrap();
        assert!(rep.is_complete(), "{:?}", rep.failed);

        assert_eq!(seen.len(), 2, "两个文件都该汇报进度，实际 {seen:?}");
        for (_, idx, total) in &seen {
            assert_eq!(*total, 2, "总数应当是文件数");
            assert!(*idx >= 1 && *idx <= 2, "序号越界: {idx}");
        }
        // 序号必须各不相同：都报 1 的话进度条永远停在第一个
        assert_ne!(seen[0].1, seen[1].1, "两个文件报了同一个序号");
        // 进度要真的推进到接近完成，而不是只发一次 0
        assert!(max_ratio > 0.5, "进度最高只到 {max_ratio}，没有推进到末尾");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rekey_tree_rotate_can_keep_the_same_password() {
        // 「密码不变、只让旧副本作废」是轮换的正当用法。要求必须换密码
        // 会让这个需求无法表达
        let (root, enc_root, salt, cipher) = tree_fixture("samepw");
        let old = kek_of(b"old", &salt);
        let before: Vec<Vec<u8>> =
            all_files(&enc_root).iter().map(|p| std::fs::read(p).unwrap()).collect();

        let rep = rekey_tree_with_progress(
            &enc_root,
            &[old.duplicate()],
            &[old.duplicate()],
            RekeyParams { vault_salt: &salt, cipher, rotate: true, others: crate::keyslot::OtherSlots::Carry, newcomer: crate::slotdir::SlotKind::Vault },
            None,
        )
        .unwrap();
        assert!(rep.is_complete(), "{:?}", rep.failed);
        // 密码没变 → 目录名密钥没变 → 根路径不该变
        assert_eq!(rep.root, enc_root, "目录名与密码无关，任何时候都不该变");

        // 但密文必须变了：这正是「让旧副本作废」的实质
        let after: Vec<Vec<u8>> =
            all_files(&enc_root).iter().map(|p| std::fs::read(p).unwrap()).collect();
        for b in &after {
            assert!(!before.contains(b), "密文没变，旧副本仍然等价");
        }
        // 原密码还能用
        let out = root.join("dec");
        std::fs::create_dir_all(&out).unwrap();
        let d = decrypt_tree(&enc_root, &out, &[old], &salt, cipher, None).unwrap();
        assert_eq!(d.files, 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rekey_tree_leaves_directory_names_openable() {
        // 目录名由 keep 的**第一个** KEK 派生。如果改密码后第一个 KEK 变了，
        // 目录名就解不开、整个分支进不去。这条守的是「换密码后树还能浏览」
        let (root, enc_root, salt, cipher) = tree_fixture("dirname");
        let old = kek_of(b"old", &salt);
        let new = kek_of(b"new", &salt);
        let rk =
            rekey_tree(&enc_root, &[old.duplicate()], &[new.duplicate()], &salt, cipher, crate::keyslot::OtherSlots::Carry).unwrap();
        assert!(rk.is_complete(), "{:?}", rk.failed);
        // 不再改名，所以 dirs_renamed 恒为 0。真正要守的是下面那条：
        // 换完密码整棵树仍能用新密码完整解开
        assert_eq!(rk.dirs_renamed, 0, "两层结构下换密码不该改名");
        assert_eq!(rk.root, enc_root, "根路径不该变");

        // 用新密码解整棵树。这一条是整个改动的核心：只改文件不改目录名的话，
        // 新密码开得了文件却解不开目录名，旧密码反之——两个密码都用不了
        let out = root.join("dec");
        std::fs::create_dir_all(&out).unwrap();
        let rep = decrypt_tree(&rk.root, &out, &[new], &salt, cipher, None).unwrap();
        assert_eq!(rep.files, 2, "换密码后整棵树应当仍能解开，失败: {:?}", rep.skipped);
        assert!(rep.root.join("sub/b.txt").is_file(), "子目录结构没还原对");

        // 反证：旧密码不该还能解开这棵树
        let out2 = root.join("dec-old");
        std::fs::create_dir_all(&out2).unwrap();
        assert!(
            decrypt_tree(&rk.root, &out2, &[old], &salt, cipher, None).is_err(),
            "旧密码仍能解开整棵树——改密码没生效"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 收集树里所有密文文件，按路径排序好让比较稳定。
    fn all_files(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        walk(root, &mut out);
        out.sort();
        out
    }

    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "omy") {
                out.push(p);
            }
        }
    }

    fn kek() -> Kek {
        Kek::from_password(b"pw", &[3u8; 16], Argon2Params::TEST_WEAK).unwrap()
    }

    /// 造一棵测试树。
    fn make_tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("omy-tree-{tag}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("文档/草稿")).unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::write(root.join("a.txt"), b"content of a").unwrap();
        std::fs::write(root.join("文档/报告.docx"), b"report body").unwrap();
        std::fs::write(root.join("文档/草稿/draft.md"), b"# draft").unwrap();
        root
    }

    fn opts() -> EncryptOptions {
        EncryptOptions { argon2: Argon2Params::TEST_WEAK, ..EncryptOptions::default() }
    }

    /// 造一个「够长到触发截断 + 边车、又能真正创建出来」的目录名。
    ///
    /// 两个约束是相反方向的，必须同时满足：
    ///
    /// - **下限**：明文超过 128 字节，密文 base32 编码后才会超过 255，
    ///   走截断 + 边车那条路。低于它测的就不是这条路径了。
    /// - **上限**：Linux 单个路径组件上限是 255 **字节**，超了
    ///   `create_dir_all` 直接报 `File name too long`（ENAMETOOLONG）。
    ///
    /// 这里刻意不写 `"某某".repeat(45)` 这种字面量：Windows 按 UTF-16
    /// 计数，同样的字面量在本机建得出来、在 Linux 上建不出来，于是
    /// **本地全绿而 CI 挂**，报错还只是一句 os error 36，看不出是名字太长。
    /// 按字节算长度就不会有这种平台差异。
    fn long_dir_name(unit: &str) -> String {
        let unit_len = unit.len();
        assert!(unit_len > 0, "重复单元不能为空");
        // 取 200 字节上下：稳稳越过 128 的下限，又离 255 有余量
        let times = 200_usize.div_euclid(unit_len).max(1);
        let name = unit.repeat(times);
        assert!(
            name.len() > 128,
            "目录名 {} 字节，不足以触发截断+边车",
            name.len()
        );
        assert!(
            name.len() <= 255,
            "目录名 {} 字节，超过 Linux 单组件上限，测试自身会建不出目录",
            name.len()
        );
        name
    }

    #[cfg(unix)]
    #[test]
    fn tree_mode_reports_symlinks_as_skipped_and_does_not_follow() {
        // 树形模式存不下链接（每个条目是独立 .omy 文件，没有容器索引那样的
        // 地方记目标），所以必须如实报成跳过。
        //
        // 更重要的是不能跟随：`std::fs::read` 会读到**目标的内容**，于是
        // 链接被加密成一个普通文件。解出来内容看着完全正常，只是类型从
        // 链接变成了文件——不比对类型根本发现不了。
        let root = std::env::temp_dir().join("omy-tree-symlink-src");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("real.txt"), b"real body").unwrap();
        std::os::unix::fs::symlink("real.txt", root.join("link.txt")).unwrap();

        let out = std::env::temp_dir().join("omy-tree-symlink-out");
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).unwrap();

        let ks = [kek()];
        let rep = encrypt_tree(&root, &out, &ks, &[3u8; 16], &opts(), None).unwrap();

        assert_eq!(rep.files, 1, "只有 real.txt 该被加密；跟随链接会变成 2");
        assert!(
            rep.skipped.iter().any(|s| s.reason == SkipReason::Symlink),
            "链接必须如实报成跳过，实际 {:?}",
            rep.skipped
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn find_any_file_skips_the_name_sidecar() {
        // 边车文件叫 `.omy-name`，它以 `.omy` 开头但不是加密文件。
        // 把它当成样本去读头部只会失败，而失败的表现是「解不开目录名」，
        // 会被误认为密码不对。
        //
        // 这条同时守「只有子目录时要能往下找」：根目录下没有直接的文件。
        let root = std::env::temp_dir().join("omy-find-any-sidecar");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        // 边车放在**上层**，真文件放在下层：如果实现按广度优先且不排除
        // 边车，就会先撞上边车
        std::fs::write(root.join(crate::dirname::DIRNAME_SIDECAR), b"not a file").unwrap();
        std::fs::write(root.join("sub/aabb.omy"), b"pretend header").unwrap();

        let got = find_any_file(&root).expect("应当找到子目录里的 .omy");
        assert_eq!(
            got.file_name().and_then(|s| s.to_str()),
            Some("aabb.omy"),
            "拿到的必须是真加密文件而不是边车，实际 {got:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_any_file_returns_none_for_tree_without_files() {
        // 只有目录没有文件时必须返回 None 而不是随便给一个路径。
        // 给错的话调用方会拿它去读头部，得到一个含糊的 IO 错误
        let root = std::env::temp_dir().join("omy-find-any-empty");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        assert!(find_any_file(&root).is_none(), "空树应当返回 None");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn roundtrips_whole_tree() {
        let src = make_tree("round");
        let enc_parent = std::env::temp_dir().join("omy-tree-round-enc");
        let dec_parent = std::env::temp_dir().join("omy-tree-round-dec");
        let _ = std::fs::remove_dir_all(&enc_parent);
        let _ = std::fs::remove_dir_all(&dec_parent);
        std::fs::create_dir_all(&enc_parent).unwrap();
        std::fs::create_dir_all(&dec_parent).unwrap();

        let ks = [kek()];
        let rep = encrypt_tree(&src, &enc_parent, &ks, &[3u8; 16], &opts(), None).unwrap();
        assert_eq!(rep.files, 3, "三个文件都要加密");
        assert_eq!(rep.dirs, 4, "根 + 文档 + 草稿 + empty");

        let out = decrypt_tree(
            &rep.root,
            &dec_parent,
            &ks,
            &[3u8; 16],
            CipherId::ChaCha20Poly1305,
            None,
        )
        .unwrap();

        // 逐个核对内容，而不只看文件数——数量对但内容串位是最难查的形态
        assert_eq!(
            std::fs::read(out.root.join("a.txt")).unwrap(),
            b"content of a"
        );
        assert_eq!(
            std::fs::read(out.root.join("文档/报告.docx")).unwrap(),
            b"report body"
        );
        assert_eq!(
            std::fs::read(out.root.join("文档/草稿/draft.md")).unwrap(),
            b"# draft"
        );
        assert!(out.root.join("empty").is_dir(), "空目录也要还原");
        assert_eq!(
            out.root.file_name().unwrap().to_string_lossy(),
            "omy-tree-round",
            "根目录名要还原成原名"
        );

        for p in [&src, &enc_parent, &dec_parent] {
            let _ = std::fs::remove_dir_all(p);
        }
    }

    #[test]
    fn no_plaintext_name_appears_on_disk() {
        // 这是树形模式的核心承诺：结构可见但名字不可见。
        // 遍历密文树的所有路径，确认没有任何明文名残留
        let src = make_tree("names");
        let enc_parent = std::env::temp_dir().join("omy-tree-names-enc");
        let _ = std::fs::remove_dir_all(&enc_parent);
        std::fs::create_dir_all(&enc_parent).unwrap();

        let ks = [kek()];
        let rep = encrypt_tree(&src, &enc_parent, &ks, &[3u8; 16], &opts(), None).unwrap();

        let mut all = Vec::new();
        collect_paths(&rep.root, &mut all);
        let joined = all.join("|");
        for leaked in ["文档", "草稿", "报告", "draft", "a.txt", "empty"] {
            assert!(
                !joined.contains(leaked),
                "明文名 {leaked} 出现在密文树的路径里：{joined}"
            );
        }

        for p in [&src, &enc_parent] {
            let _ = std::fs::remove_dir_all(p);
        }
    }

    #[test]
    fn structure_is_preserved_and_therefore_leaked() {
        // 反证：树形模式**故意**保留结构。这条断言存在的意义是让
        // 「泄露了什么」变成可验证的事实，而不是文档里一句提醒——
        // 哪天有人以为这个模式也藏结构，这条会告诉他不是
        let src = make_tree("leak");
        let enc_parent = std::env::temp_dir().join("omy-tree-leak-enc");
        let _ = std::fs::remove_dir_all(&enc_parent);
        std::fs::create_dir_all(&enc_parent).unwrap();

        let ks = [kek()];
        let rep = encrypt_tree(&src, &enc_parent, &ks, &[3u8; 16], &opts(), None).unwrap();

        // 不解密也能数出：3 个文件、4 层结构
        let mut files = 0;
        let mut dirs = 0;
        count(&rep.root, &mut files, &mut dirs);
        assert_eq!(files, 3, "文件数对外可见——这正是 N6 声明的泄露");
        assert_eq!(dirs, 4, "目录数同样可见");

        // 改用两层目录名结构后，每个密文目录都恒定带一份 .omy-keys。
        // 这条把新增的泄露面钉成事实：**边车个数等于目录个数**。
        // 边车长度固定 408 字节，所以不泄露钥匙数量；但它确实又多了
        // 一个「这是 omy 加密目录」的指纹。
        //
        // 反过来这条也守着「每个目录都必须有边车」：少一个，那个目录
        // 被单独拷走之后名字就永远解不开了
        let mut sidecars = 0;
        count_sidecars(&rep.root, &mut sidecars);
        assert_eq!(sidecars, dirs, "每个密文目录都该有一份边车");

        // 文案必须具体到「能数出多少文件」，而不是抽象的「泄露元数据」
        let notice = TreeReport::leak_notice();
        assert!(notice.contains("多少文件"), "告知文案要说清泄露什么");
        assert!(notice.contains("看不到文件名"), "也要说清藏住了什么");

        for p in [&src, &enc_parent] {
            let _ = std::fs::remove_dir_all(p);
        }
    }

    #[test]
    fn wrong_password_cannot_decrypt_tree() {
        let src = make_tree("wrongpw");
        let enc_parent = std::env::temp_dir().join("omy-tree-wrongpw-enc");
        let dec_parent = std::env::temp_dir().join("omy-tree-wrongpw-dec");
        for p in [&enc_parent, &dec_parent] {
            let _ = std::fs::remove_dir_all(p);
            std::fs::create_dir_all(p).unwrap();
        }

        let rep =
            encrypt_tree(&src, &enc_parent, &[kek()], &[3u8; 16], &opts(), None).unwrap();

        let bad = Kek::from_password(b"wrong", &[3u8; 16], Argon2Params::TEST_WEAK).unwrap();
        assert!(
            decrypt_tree(
                &rep.root,
                &dec_parent,
                &[bad],
                &[3u8; 16],
                CipherId::ChaCha20Poly1305,
                None
            )
            .is_err(),
            "错密码必须解不开"
        );

        for p in [&src, &enc_parent, &dec_parent] {
            let _ = std::fs::remove_dir_all(p);
        }
    }

    #[test]
    fn same_content_files_get_different_disk_names() {
        // 磁盘名取 file_uuid 而不是名字/内容的哈希。若取后者，
        // 两个同名或同内容的文件会得到相同磁盘名——既撞名，
        // 又泄露「这两个文件一样」
        let root = std::env::temp_dir().join("omy-tree-dup");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("d1")).unwrap();
        std::fs::create_dir_all(root.join("d2")).unwrap();
        std::fs::write(root.join("d1/same.txt"), b"identical").unwrap();
        std::fs::write(root.join("d2/same.txt"), b"identical").unwrap();

        let enc_parent = std::env::temp_dir().join("omy-tree-dup-enc");
        let _ = std::fs::remove_dir_all(&enc_parent);
        std::fs::create_dir_all(&enc_parent).unwrap();

        let rep =
            encrypt_tree(&root, &enc_parent, &[kek()], &[3u8; 16], &opts(), None).unwrap();
        let mut names = Vec::new();
        collect_file_names(&rep.root, &mut names);
        assert_eq!(names.len(), 2);
        assert_ne!(names[0], names[1], "同名同内容的文件不该得到相同磁盘名");

        for p in [&root, &enc_parent] {
            let _ = std::fs::remove_dir_all(p);
        }
    }

    #[test]
    fn long_directory_name_survives_roundtrip() {
        // 超长目录名走截断 + 边车文件那条路。这条端到端确认边车真的
        // 被写进去且被读出来——单测里 encrypt_dirname 返回 sidecar
        // 不代表调用方写了它
        let root = std::env::temp_dir().join("omy-tree-long");
        let _ = std::fs::remove_dir_all(&root);
        // 长度要同时满足两个约束，见 `long_dir_name` 的说明
        let long = long_dir_name("很长的目录名");
        std::fs::create_dir_all(root.join(&long)).unwrap();
        std::fs::write(root.join(&long).join("x.txt"), b"deep").unwrap();

        let enc_parent = std::env::temp_dir().join("omy-tree-long-enc");
        let dec_parent = std::env::temp_dir().join("omy-tree-long-dec");
        for p in [&enc_parent, &dec_parent] {
            let _ = std::fs::remove_dir_all(p);
            std::fs::create_dir_all(p).unwrap();
        }

        let rep =
            encrypt_tree(&root, &enc_parent, &[kek()], &[3u8; 16], &opts(), None).unwrap();
        assert!(rep.long_names >= 1, "该报告有超长目录名");

        let out = decrypt_tree(
            &rep.root,
            &dec_parent,
            &[kek()],
            &[3u8; 16],
            CipherId::ChaCha20Poly1305,
            None,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(out.root.join(&long).join("x.txt")).unwrap(),
            b"deep",
            "超长目录名要能完整还原"
        );

        for p in [&root, &enc_parent, &dec_parent] {
            let _ = std::fs::remove_dir_all(p);
        }
    }

    #[test]
    fn sidecar_file_is_not_restored_as_user_data() {
        // 边车文件是我们自己的记账。还原时把它当用户文件写出来，
        // 用户会在自己的目录里看到一个莫名的 .omy-name
        let root = std::env::temp_dir().join("omy-tree-sc");
        let _ = std::fs::remove_dir_all(&root);
        let long = long_dir_name("长目录名");
        std::fs::create_dir_all(root.join(&long)).unwrap();
        std::fs::write(root.join(&long).join("f.txt"), b"x").unwrap();

        let enc_parent = std::env::temp_dir().join("omy-tree-sc-enc");
        let dec_parent = std::env::temp_dir().join("omy-tree-sc-dec");
        for p in [&enc_parent, &dec_parent] {
            let _ = std::fs::remove_dir_all(p);
            std::fs::create_dir_all(p).unwrap();
        }

        let rep =
            encrypt_tree(&root, &enc_parent, &[kek()], &[3u8; 16], &opts(), None).unwrap();
        // 前提校验：这条测试的意义在于「边车文件存在时不被当用户数据还原」，
        // 所以必须先确认真的产生了边车。否则名字一旦不够长就不走截断那条路，
        // 测试会在什么都没覆盖的情况下照样变绿——变异测试实测到过这个假绿。
        assert!(
            rep.long_names >= 1,
            "该用例需要触发截断+边车，实际 long_names={}",
            rep.long_names
        );

        let out = decrypt_tree(
            &rep.root,
            &dec_parent,
            &[kek()],
            &[3u8; 16],
            CipherId::ChaCha20Poly1305,
            None,
        )
        .unwrap();

        let mut all = Vec::new();
        collect_paths(&out.root, &mut all);
        assert!(
            !all.iter().any(|p| p.contains(DIRNAME_SIDECAR)),
            "还原结果里不该出现边车文件：{all:?}"
        );
        // 上面那条断言不够：把 `name == DIRNAME_SIDECAR` 的跳过删掉后，
        // 边车文件会被 is_omy_file 拦下、不会写出去，所以那条依然通过。
        // 但它会以 NotRegular 出现在 skipped 里——用户看到一个莫名的
        // 「跳过了 .omy-name」，会以为自己的数据丢了东西。
        // 干净的树还原后 skipped 必须是空的
        assert!(
            out.skipped.is_empty(),
            "干净的树还原后不该有跳过项，实际 {:?}",
            out.skipped
        );

        for p in [&root, &enc_parent, &dec_parent] {
            let _ = std::fs::remove_dir_all(p);
        }
    }

    #[test]
    fn rekey_leaves_folders_from_older_versions_untouched() {
        let (src, enc) = (make_tree("outdated"), std::env::temp_dir().join("omy-tree-outdated-enc"));
        let _ = std::fs::remove_dir_all(&enc);
        std::fs::create_dir_all(&enc).unwrap();
        let (salt, cipher) = ([3u8; 16], CipherId::ChaCha20Poly1305);
        let root = encrypt_tree(&src, &enc, &[kek()], &salt, &opts(), None).unwrap().root;
        let sub = std::fs::read_dir(&root).unwrap().flatten().map(|e| e.path()).find(|p| p.is_dir()).unwrap();
        let age = |dir: &Path| {
            let path = dir.join(crate::dirsidecar::KEYS_SIDECAR);
            let mut blob = std::fs::read(&path).unwrap();
            *blob.get_mut(8).unwrap() = 1;
            std::fs::write(&path, &blob).unwrap();
            (path, blob)
        };
        let fresh = kek_of(b"next", &salt);
        let params = || RekeyParams {
            vault_salt: &salt, cipher, rotate: false,
            others: crate::keyslot::OtherSlots::Carry, newcomer: crate::slotdir::SlotKind::Vault,
        };

        // 不这样会怎样：旧格式被当成「边车坏了」，拿外层的 DK 重建一份盖上去，
        // 那个子文件夹的名字连旧版本也打不开了
        let (path, before) = age(&sub);
        let rep = rekey_tree_with_progress(&root, &[kek()], &[fresh.duplicate()], params(), None).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before, "旧格式的边车被改写了");
        assert!(rep.failed.iter().any(|(p, _)| *p == sub), "没有报出来：{:?}", rep.failed);

        // 不这样会怎样：文件都换成了新密码，根目录的名字却还只认旧密码
        let (_, _) = age(&root);
        let got = rekey_tree_with_progress(&root, &[fresh], &[kek()], params(), None);
        assert!(matches!(got, Err(Error::OutdatedFolder)), "{got:?}");
        for p in [&src, &enc] {
            let _ = std::fs::remove_dir_all(p);
        }
    }

    #[test]
    fn malicious_directory_names_cannot_escape() {
        // 目录名同样来自密文。文件名那条路径早就过了 sanitize，目录名却直接
        // 拼接：根目录名写成 `..`，整棵树就被还原到用户选的目录之外。
        let sandbox = std::env::temp_dir().join("omy-tree-evil-dir-sandbox");
        let _ = std::fs::remove_dir_all(&sandbox);
        let (enc, dec) = (sandbox.join("enc"), sandbox.join("a/b"));
        std::fs::create_dir_all(&enc).unwrap();
        std::fs::create_dir_all(&dec).unwrap();
        let src = make_tree("evil-dir");
        let salt = [3u8; 16];
        let cipher = CipherId::ChaCha20Poly1305;
        let root = encrypt_tree(&src, &enc, &[kek()], &salt, &opts(), None).unwrap().root;
        let dk = read_keys_sidecar(&root, &[kek()], &salt, cipher).unwrap();
        let rename = |dir: &Path, evil: &str| {
            let name = crate::dirname::encrypt_dirname_with(evil, &dk, &random_nonce(), cipher).unwrap();
            let to = dir.with_file_name(&name.disk_name);
            std::fs::rename(dir, &to).unwrap();
            to
        };
        let sub = std::fs::read_dir(&root).unwrap().flatten().map(|e| e.path()).find(|p| p.is_dir()).unwrap();
        rename(&sub, "..");
        let root = rename(&root, "..");

        let out = decrypt_tree(&root, &dec, &[kek()], &salt, cipher, None).unwrap();
        assert!(out.root.starts_with(&dec) && out.root != dec, "根目录名是 .. 时跑到了 {}", out.root.display());
        let mut at: Vec<_> = std::fs::read_dir(sandbox.join("a")).unwrap().flatten().map(|e| e.file_name()).collect();
        at.sort();
        assert_eq!(at, ["b"], "目标目录外面不能多出任何东西");
        let beside: Vec<_> = std::fs::read_dir(&dec).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(beside, [out.root], "子目录名是 .. 时内容落到了还原根目录旁边");

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&sandbox);
    }

    #[test]
    fn malicious_filename_in_ciphertext_cannot_escape() {
        // 文件名来自**密文内部**，是攻击者可控的：拿到密钥的人（或另一个
        // 实现）可以造一个 TLV_FILENAME 写着 `../../evil.txt` 的文件。
        // 还原时若不过 sanitize，写盘位置就跑到目标目录之外去了。
        //
        // 变异测试抓出来的缺口：原有的 roundtrip 测试用的都是正常文件名，
        // 把 sanitize 那行删掉照样全绿。这条断言必须用真正带 `../` 的名字。
        //
        // 逃逸落点必须留在自己的沙盒里。第一版把 dec_parent 直接放在
        // 系统临时目录下，于是变异跑的时候真的在 %TEMP% 根上写出了
        // `escaped.txt`——它留在那儿，导致**还原源码后这条测试依然失败**，
        // 看起来像产品有问题。所以套一层 sandbox/a/b：`../..` 最远只能
        // 逃到 sandbox 内，随 remove_dir_all 一起清掉。
        let sandbox = std::env::temp_dir().join("omy-tree-evil-sandbox");
        let _ = std::fs::remove_dir_all(&sandbox);
        let enc_parent = sandbox.join("enc");
        let dec_parent = sandbox.join("a/b");
        for p in [&enc_parent, &dec_parent] {
            std::fs::create_dir_all(p).unwrap();
        }

        // 先正常加密一棵树，拿到密文根目录
        let src = make_tree("evil");
        let ks = [kek()];
        let rep = encrypt_tree(&src, &enc_parent, &ks, &[3u8; 16], &opts(), None).unwrap();

        // 手工造一个文件名带路径逃逸的加密文件，塞进密文目录
        let mut evil = opts();
        evil.filename = Some(String::from("../../escaped.txt"));
        let rnd = RandomMaterial::generate();
        let ef = crate::file::encrypt(b"pwned", &ks, &[3u8; 16], &evil, &rnd).unwrap();
        std::fs::write(rep.root.join("deadbeef.omy"), &ef.bytes).unwrap();

        let out = decrypt_tree(
            &rep.root,
            &dec_parent,
            &ks,
            &[3u8; 16],
            CipherId::ChaCha20Poly1305,
            None,
        )
        .unwrap();

        // 还原根目录之外的每一层都不能出现那个文件
        for up in [sandbox.join("a"), sandbox.clone(), dec_parent.clone()] {
            let leaked = up.join("escaped.txt");
            assert!(!leaked.exists(), "文件逃出了还原根目录：{}", leaked.display());
        }
        // 内容应当落在还原根目录内，名字里的分隔符被替换掉
        let mut names = Vec::new();
        collect_file_names(&out.root, &mut names);
        assert!(
            names.iter().any(|n| n.contains("escaped.txt") && !n.contains('/')),
            "逃逸名应被清洗后留在根目录内，实际 {names:?}"
        );

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&sandbox);
    }

    #[test]
    fn rejects_non_directory() {
        let f = std::env::temp_dir().join("omy-tree-not-dir.txt");
        std::fs::write(&f, b"x").unwrap();
        assert!(
            encrypt_tree(&f, &std::env::temp_dir(), &[kek()], &[3u8; 16], &opts(), None).is_err(),
            "对文件调用必须报错"
        );
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn progress_reports_every_file() {
        let src = make_tree("prog");
        let enc_parent = std::env::temp_dir().join("omy-tree-prog-enc");
        let _ = std::fs::remove_dir_all(&enc_parent);
        std::fs::create_dir_all(&enc_parent).unwrap();

        let mut seen = Vec::new();
        let mut cb = |n: &str, s: u64| seen.push((n.to_owned(), s));
        let rep =
            encrypt_tree(&src, &enc_parent, &[kek()], &[3u8; 16], &opts(), Some(&mut cb)).unwrap();
        assert_eq!(seen.len(), rep.files, "每个文件都要回调一次");

        for p in [&src, &enc_parent] {
            let _ = std::fs::remove_dir_all(p);
        }
    }

    // ---- 测试辅助 ----

    fn collect_paths(dir: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            out.push(e.file_name().to_string_lossy().into_owned());
            if e.path().is_dir() {
                collect_paths(&e.path(), out);
            }
        }
    }

    fn collect_file_names(dir: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            if e.path().is_dir() {
                collect_file_names(&e.path(), out);
                continue;
            }
            // 边车不是用户文件。算进来会让「两个同内容文件磁盘名不同」
            // 这类断言拿到一堆同名的 .omy-keys，看着像磁盘名撞了
            let name = e.file_name().to_string_lossy().into_owned();
            if name == crate::dirsidecar::KEYS_SIDECAR || name == DIRNAME_SIDECAR {
                continue;
            }
            out.push(name);
        }
    }

    /// 数用户文件与目录。
    ///
    /// 边车不计入：它是我们自己的记账，不是用户数据。把它算进来的话
    /// 「外界能数出几个文件」会虚增一倍——那不是真实的泄露面，
    /// 会让 N6 那条断言失去意义。
    fn count(dir: &Path, files: &mut usize, dirs: &mut usize) {
        *dirs = dirs.saturating_add(1);
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            if e.path().is_dir() {
                count(&e.path(), files, dirs);
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if name == crate::dirsidecar::KEYS_SIDECAR || name == DIRNAME_SIDECAR {
                continue;
            }
            *files = files.saturating_add(1);
        }
    }

    /// 数边车个数，用于断言「每个密文目录都有一份」。
    fn count_sidecars(dir: &Path, n: &mut usize) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            if e.path().is_dir() {
                count_sidecars(&e.path(), n);
            } else if e.file_name().to_string_lossy() == crate::dirsidecar::KEYS_SIDECAR {
                *n = n.saturating_add(1);
            }
        }
    }
}
