//! `omy encrypt`：加密文件或目录。
//!
//! # 批量加密复用 KEK
//!
//! 对多个文件加密时**只跑一次 Argon2**，之后每个文件用同一个 KEK 走 HKDF
//! 派生各自的 slot 密钥。实测差距约 300,000 倍（见验证报告 3.2.1），
//! 这不是优化而是可用性前提。
//!
//! # 原子写入
//!
//! 每个输出文件都经 `tmp → fsync → rename → fsync 父目录`，
//! 中途崩溃不会留下看似正常实则损坏的文件（风险登记册 R6）。

use super::{Cipher, Ctx, KdfProfile, NameMode, OriginalAction};
use crate::i18n::t;
use crate::output::{human_bytes, parse_size};
use crate::progress::Progress;
use crate::password::{PasswordSource, read_password};
use anyhow::{Context as _, Result, bail};
use clap::Args as ClapArgs;
use omy_core::pack::SkipReason;
use omy_core::crypto::Kek;
use omy_core::file::{EncryptOptions, RandomMaterial};
use serde_json::json;
use std::path::{Path, PathBuf};

/// `encrypt` 的参数。
#[derive(Debug, ClapArgs)]
pub struct Args {
    /// 待加密的文件或目录
    #[arg(required = true)]
    pub paths: Vec<PathBuf>,

    /// 输出路径（单个输入时有效）
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// 批量输出目录
    #[arg(long, value_name = "DIR")]
    pub output_dir: Option<PathBuf>,

    /// 输出文件已存在时覆盖它。默认报错退出。
    ///
    /// 同一次命令里两个输入得到同一个输出路径时**总是**报错，不受它影响：
    /// 那一定会丢掉其中一份。
    #[arg(long)]
    pub force: bool,

    /// 文件名处理模式
    #[arg(long, value_enum, value_name = "MODE")]
    pub name_mode: Option<NameMode>,

    /// 槽位模式：deniable 不可枚举（默认），managed 可精确管理
    ///
    /// managed 让渡的是「对已经能打开这个文件的人，无法再隐瞒还有几个
    /// 密码」——对打不开的人两者保护的一样多，因为目录本身是加密的。
    #[arg(long, value_enum, value_name = "MODE")]
    pub slot_mode: Option<SlotMode>,

    /// 从环境变量读取密码（传变量名）
    #[arg(long, value_name = "VAR")]
    pub password_env: Option<String>,

    /// 从文件读取密码
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,

    /// 从标准输入读取密码
    #[arg(long)]
    pub password_stdin: bool,

    /// 仅公钥加密，不提示输入密码；必须提供公钥并保留原件
    #[arg(long, conflicts_with_all = ["password_env", "password_file", "password_stdin", "add_password"])]
    pub no_password: bool,
    /// 公钥文本或本机保存的公钥指纹，可重复，单对象最多 8 个
    #[arg(long)]
    pub public_key: Vec<String>,
    /// 公钥文本文件，可重复
    #[arg(long)]
    pub public_key_file: Vec<PathBuf>,

    /// 追加更多密码 slot（可重复，最多 8 个）。仅交互式输入。
    #[arg(long, action = clap::ArgAction::Count)]
    pub add_password: u8,

    /// KDF 档位
    #[arg(long, value_enum, value_name = "PROFILE")]
    pub kdf_profile: Option<KdfProfile>,

    /// 加入已有库：复用该文件（或该目录下任一文件）的 vault salt 与 KDF 参数
    ///
    /// 不指定时会生成新的随机 salt，产出的文件**自成一库**——
    /// 即使用同一个密码，也需要为它单独跑一次 Argon2 才能解开。
    /// 分批加密到同一个文件夹时必须指定这个参数，否则每批都是独立的库。
    #[arg(long, value_name = "PATH")]
    pub vault: Option<PathBuf>,

    /// AEAD 算法
    #[arg(long, value_enum, value_name = "CIPHER")]
    pub cipher: Option<Cipher>,

    /// 分块大小，如 256K / 1M / 4M
    #[arg(long, value_name = "SIZE")]
    pub chunk_size: Option<String>,

    /// 启用 zstd 压缩
    #[arg(long)]
    pub compress: bool,

    /// zstd 压缩级别（1–19）
    #[arg(long, value_name = "N")]
    pub compress_level: Option<i32>,

    /// 目录加密模式：container 打包成单文件，tree 逐个加密
    #[arg(long, value_enum, value_name = "MODE", default_value = "container")]
    pub mode: DirMode,

    /// 加密后如何处理原文件：keep | trash | delete
    ///
    /// 不指定时取配置文件的 `defaults.original_action`（默认 keep）。
    /// `trash` 与 `delete` 都需要 `--yes` 或交互确认。
    #[arg(long, value_enum, value_name = "ACTION")]
    pub original: Option<OriginalAction>,

    /// 缩略图模式：auto | none
    ///
    /// 契约见 `docs/research/09-cli-design.md`。`auto` 对图片缩放原图、
    /// 对视频抽帧；`none` 完全不生成。
    #[arg(long, value_name = "MODE", default_value = "auto")]
    pub thumbnail: String,

    /// 视频取帧时间点，如 `00:01:23` 或 `83` 或 `83.5`
    ///
    /// 只对视频有效。不指定则自动取时长 10% 处（避开片头黑帧）。
    #[arg(long, value_name = "T")]
    pub thumbnail_frame: Option<String>,

    /// 不写入媒体元信息（`TLV_MEDIA_META`）
    ///
    /// 默认写入。它让列表页无需解密探测就能判断能否内嵌播放。
    #[arg(long)]
    pub no_media_meta: bool,

    /// 不缓存 MP4 的 moov box（`TLV_MOOV_CACHE`）
    ///
    /// 默认缓存。缓存后起播可省掉两次 seek，局域网播放与缺片播放收益最大。
    #[arg(long)]
    pub no_moov_cache: bool,
}

/// 把原文件移到系统回收站。
///
/// 单独抽成一个函数是因为两处处置逻辑（单文件与容器）都要做同一件事，
/// 而它还带一个平台分支——两处各写一遍的话，将来只会改一处。
/// **改这里时注意两个调用点都受影响。**
///
/// # 为什么 Android 要单独一支
///
/// `trash` 5.2 在 Android 上不提供任何实现，所以那里连依赖都不声明
/// （见 Cargo.toml 的 `[target.'cfg(not(target_os = "android"))'.dependencies]`）。
/// 此时必须**明确报不支持**，绝不能退回 `remove_file`：用户选「回收站」
/// 要的就是能后悔，悄悄改成永久删除就是数据丢失。
///
/// # Errors
///
/// 移动失败，或当前平台没有回收站。
#[cfg(not(target_os = "android"))]
fn move_original_to_trash(orig: &Path) -> Result<()> {
    trash::delete(orig).map_err(|e| anyhow::anyhow!("移到回收站失败 {}: {e}", orig.display()))
}

/// Android 没有回收站，如实报错而不是降级成永久删除。
///
/// # Errors
///
/// 恒为错误。
#[cfg(target_os = "android")]
fn move_original_to_trash(orig: &Path) -> Result<()> {
    bail!(
        "当前平台没有回收站，无法移动 {}；请改用 --original keep 或 --original delete",
        orig.display()
    )
}

/// 解析取帧时间点。
///
/// 接受三种写法，因为用户习惯不一：
///
/// - `83` / `83.5`：直接是秒
/// - `01:23` / `01:23.5`：分:秒
/// - `00:01:23`：时:分:秒
///
/// # Errors
///
/// 格式无法识别、含非数字字段或数值为负时返回错误。
fn parse_timecode(s: &str) -> Result<f64> {
    let t = s.trim();
    if t.is_empty() {
        bail!("取帧时间点不能为空");
    }
    let parts: Vec<&str> = t.split(':').collect();
    // 逐段解析，任何一段非法都要报错而不是当成 0——
    // 静默取 0 秒会让用户以为设置生效了，实际拿到的是首帧
    let nums: Result<Vec<f64>> = parts
        .iter()
        .map(|p| {
            p.parse::<f64>()
                .map_err(|_| anyhow::anyhow!("时间点 `{s}` 含无法解析的字段 `{p}`"))
        })
        .collect();
    let nums = nums?;

    let secs = match nums.as_slice() {
        [s] => *s,
        [m, s] => m * 60.0 + s,
        [h, m, s] => h * 3600.0 + m * 60.0 + s,
        _ => bail!("时间点 `{s}` 格式不支持，请用 秒 / 分:秒 / 时:分:秒"),
    };
    if !secs.is_finite() || secs < 0.0 {
        bail!("时间点 `{s}` 必须是非负数");
    }
    Ok(secs)
}

/// 由命令行参数构造媒体准备选项。
///
/// # 为什么 `auto` 用 `VideoAuto` 而非按扩展名分派
///
/// `omy_media::prepare` 内部会先尝试图片解码、再走 ffprobe，
/// 自己就能分辨类型。按扩展名猜反而会错——用户完全可能把 PNG
/// 命名成 `.dat`。所以这里只表达"要自动处理"，具体分派交给下层。
///
/// # Errors
///
/// `--thumbnail` 取值非法或 `--thumbnail-frame` 无法解析时返回错误。
fn build_prepare_options(a: &Args) -> Result<omy_media::PrepareOptions> {
    let thumb = match a.thumbnail.trim().to_ascii_lowercase().as_str() {
        "none" => omy_media::ThumbSource::None,
        "auto" => match &a.thumbnail_frame {
            // 用户指定了帧：尊重它（需求确认项 B.2）
            Some(tc) => omy_media::ThumbSource::VideoAt(parse_timecode(tc)?),
            // 交给 prepare 按实际内容分派。
            //
            // 早先这里写的是 `VideoAuto`，于是**图片一律拿不到缩略图**：
            // 静态图会被当成单帧视频送去抽帧，最后在 webp 编码器里报
            // Cannot allocate memory。这里看不出问题，因为此刻还没读文件内容，
            // 无从知道它是图还是视频——所以分派只能放在 prepare 里。
            None => omy_media::ThumbSource::Auto,
        },
        other => bail!(
            "--thumbnail 只接受 auto | none，收到 `{other}`\n\
             （指定图片路径作为封面的功能尚未实现）"
        ),
    };

    // 指定了 --thumbnail-frame 却又 --thumbnail none：明确报错。
    // 静默忽略会让用户以为设置生效了。
    if a.thumbnail_frame.is_some() && thumb == omy_media::ThumbSource::None {
        bail!("--thumbnail-frame 与 --thumbnail none 冲突：不生成缩略图时指定帧无意义");
    }

    Ok(omy_media::PrepareOptions {
        media_meta: !a.no_media_meta,
        moov_cache: !a.no_moov_cache,
        thumbnail: thumb,
        ..omy_media::PrepareOptions::default()
    })
}

/// 目录加密模式，对应决策 D-05。
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DirMode {
    /// 打包成单个 .omy，完全隐藏目录结构
    Container,
    /// 逐个加密，保持目录结构，支持增量同步
    Tree,
}

/// 槽位模式（规范 §3.5）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SlotMode {
    /// 槽位不可枚举，连你自己也分不清哪个槽是谁的
    Deniable,
    /// 可枚举槽位类型，能精确删除某个密码而保住恢复码
    Managed,
}

/// 执行 `encrypt`。
///
/// # Errors
///
/// 输入不存在、密码读取失败、加密失败或写入失败时返回错误。
pub fn run(ctx: &Ctx<'_>, a: &Args) -> Result<()> {
    if a.output.is_some() && a.paths.len() > 1 {
        bail!("-o/--output 只能用于单个输入；多个输入请用 --output-dir");
    }

    // 参数优先级：命令行 > 配置文件 > 内置默认
    let profile = match a.kdf_profile {
        Some(p) => p,
        None => KdfProfile::from_name(&ctx.cfg.defaults.kdf_profile)?,
    };
    let cipher = match a.cipher {
        Some(c) => c,
        None => Cipher::from_name(&ctx.cfg.defaults.cipher)?,
    };
    let chunk = match &a.chunk_size {
        Some(s) => parse_size(s)?,
        None => parse_size(&ctx.cfg.defaults.chunk_size)?,
    };
    let chunk_u32 = u32::try_from(chunk)
        .map_err(|_| anyhow::anyhow!("分块大小 {chunk} 超出 u32 范围"))?;
    let name_mode = match a.name_mode {
        Some(m) => m,
        None => NameMode::from_name(&ctx.cfg.defaults.name_mode)?,
    };
    // 与 name_mode 同构：命令行优先，否则回落到配置文件。
    // 解析放在读密码之前——配置里写错值应当立刻报错，
    // 而不是让用户白输一遍密码再失败
    let original = match a.original {
        Some(m) => m,
        None => OriginalAction::from_name(&ctx.cfg.defaults.original_action)?,
    };
    let compress = a.compress || ctx.cfg.compress.enabled;
    let level = a.compress_level.unwrap_or(ctx.cfg.compress.level);
    if compress && !(1..=19).contains(&level) {
        bail!("压缩级别必须在 1–19 之间，当前为 {level}");
    }

    // 输出路径全部先算好、查完冲突再动手：冲突若到第 50 个文件才发现，前面的
    // 原件可能已经删了。放在读密码之前，理由与上面的参数检查相同
    let jobs = plan_outputs(a, original)?;

    // 媒体准备选项。在循环外算一次：解析时间点可能报错，
    // 应当在读密码**之前**就失败——让用户白输一遍密码再报参数错误很糟。
    let prep_opts = build_prepare_options(a)?;

    // 读密码。多个 slot 时逐个提示。
    let src = PasswordSource {
        env: a.password_env.clone(),
        file: a.password_file.clone(),
        stdin: a.password_stdin,
    };
    let public_keys = super::file_keys::public_keys(ctx, &a.public_key, &a.public_key_file)?;
    if a.no_password && public_keys.is_empty() { bail!("--no-password 必须提供至少一个公钥"); }
    if a.no_password && original != OriginalAction::Keep { bail!("仅公钥加密必须 --original keep，确认对应私钥可以解密后再处理原件"); }
    let mut passwords = zeroize::Zeroizing::new(Vec::<Vec<u8>>::new());
    if !a.no_password {
        passwords.push(read_password(&src, t("prompt.password"), src.is_interactive())?);
    }
    for i in 0..a.add_password {
        let p = read_password(
            &PasswordSource::default(),
            &format!("追加密码 {}", i + 2),
            true,
        )?;
        passwords.push(p);
    }
    if passwords.len() > 8 {
        bail!("最多 8 个密码 slot，当前 {}", passwords.len());
    }

    // vault salt：同一次调用内共享，使 KEK 可复用。
    //
    // 指定 --vault 时改为沿用已有库的 salt 与 KDF 参数。
    // 这两者必须一起沿用：salt 相同但参数不同，派生出的仍是
    // 不同的 KEK，文件照样打不开——而且症状是「密码正确却解不开」，
    // 极难排查。
    let (vault_salt, params) = match &a.vault {
        Some(p) => {
            let (salt, existing) = read_vault_params(p)?;
            if a.kdf_profile.is_some() && existing != profile.params() {
                // 用户同时指定了 --vault 和 --kdf-profile 且两者冲突。
                // 不能静默采用其中之一：沿用已有参数会让 --kdf-profile
                // 失效（用户以为改了强度），采用新参数则文件进不了那个库。
                bail!(
                    "--vault 指定的库使用 m={} t={} p={}，与 --kdf-profile 的 m={} t={} p={} 冲突。\n\
                     加入已有库时不能改 KDF 参数——同一库内参数必须一致，否则同一密码会派生出不同的 KEK。\n\
                     去掉 --kdf-profile 即可沿用该库的参数。",
                    existing.m_kib, existing.t, existing.p,
                    profile.params().m_kib, profile.params().t, profile.params().p
                );
            }
            ctx.out.detail(&format!(
                "加入已有库：沿用 {} 的 vault salt 与 KDF 参数",
                p.display()
            ));
            (salt, existing)
        }
        None => (omy_core::util::random_16(), profile.params()),
    };

    ctx.out.detail(&format!(
        "派生 KEK：Argon2id m={} t={} p={}（{} 个密码，只跑一次）",
        human_bytes(u64::from(params.m_kib) * 1024),
        params.t,
        params.p,
        passwords.len()
    ));

    let mut keks = Vec::with_capacity(passwords.len());
    for pw in passwords.iter() {
        keks.push(Kek::from_password(pw, &vault_salt, params)?);
    }

    let mut results = Vec::new();
    let mut total_in = 0u64;
    let mut total_out = 0u64;

    // 本次已经写出的密文（真实路径）。大小写不敏感的文件系统上 `A.jpg` 与
    // `a.jpg` 是同一个输出，光比字面路径查不出来
    let mut written: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    for job in &jobs {
        let p = job.input.as_path();
        let meta = std::fs::metadata(p)
            .with_context(|| format!("无法访问 {}", p.display()))?;

        // 槽位目录：可管理模式才有。加密时 keks 的第 i 把占第 i 个槽，
        // 所以目录照着填即可。
        //
        // 全部记成 Vault：这条路径上收到的都是用户输入的浏览密码。恢复码
        // 与设备密钥是后续用 key recovery / key device 挂上去的，那时
        // 由各自的命令按真实类型写目录
        let slot_dir = match a.slot_mode {
            Some(SlotMode::Managed) => {
                let mut d = omy_core::slotdir::SlotDirectory::new();
                for i in 0..keks.len().min(omy_core::header::SLOT_COUNT) {
                    d.set(i, omy_core::slotdir::SlotEntry::of(
                        omy_core::slotdir::SlotKind::Vault,
                    ))?;
                }
                Some(d.encode())
            }
            Some(SlotMode::Deniable) | None => None,
        };

        // 树形模式走完全不同的流程：它自己往磁盘写很多个文件，
        // 没有单一的「明文载荷 + 密文字节」可以交给下面那条流水线。
        // 硬塞进去的话，进度条、媒体探测、JSON 契约全都要加分支判断，
        // 而它们对树形模式没有一个是适用的
        let mut base_opts = opts_base(name_mode, compress, level, chunk_u32, cipher, params, slot_dir.clone());
        base_opts.public_keys = public_keys.clone();
        if meta.is_dir() && a.mode == DirMode::Tree {
            let one = encrypt_as_tree(ctx, p, a, &keks, &vault_salt, &base_opts, original)?;
            total_in += one.0;
            total_out += one.1;
            results.push(one.2);
            continue;
        }

        // 全程流式：明文从磁盘按块读、密文按块写进原子写的临时文件，内存占用
        // 与文件大小无关。原来单文件整个读进内存、目录把所有文件拼成一个内存
        // 载荷，再在内存里拼出整个密文，几 GB 的输入峰值是文件大小的两倍以上。
        let plan = if meta.is_dir() {
            match a.mode {
                DirMode::Container => Some(build_container(ctx, p)?),
                // 上面已经 continue 掉了，这里不可能到达。
                // 写 unreachable 而不是重复一遍逻辑：两处实现迟早分歧
                DirMode::Tree => unreachable!("tree 模式已在上面处理"),
            }
        } else {
            None
        };
        let name = match &plan {
            Some(pl) => pl.root_name.clone(),
            None => p
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| String::from("unnamed")),
        };

        let out_path = job.output.clone();
        // 临写之前再查一次：规划之后到现在可能过了很久
        if let Ok(real) = out_path.canonicalize() {
            if written.contains(&real) {
                bail!(
                    "{} 刚由本次命令写出，再写会覆盖前一个输入的密文；请分开加密到不同目录",
                    out_path.display()
                );
            }
            if !a.force {
                return Err(output_exists(&out_path));
            }
        }

        // 媒体准备：探测并产出 media_meta / moov_cache / thumbnail。
        //
        // 只对**单文件**做：容器模式的载荷是多个文件拼接，
        // 整体探测毫无意义（会把第一个文件的头当成整体格式）。
        //
        // prepare_file 不返回 Err——媒体附加信息全是优化项，任何一步失败都只
        // 降级并记警告，绝不阻断加密；对大文件只读有限的前缀与 moov。
        let prepared = if plan.is_some() {
            omy_media::Prepared::default()
        } else {
            omy_media::prepare_file(p, &prep_opts)
        };
        // 警告要让用户看见，否则"为什么没有缩略图"无从排查
        for w in &prepared.warnings {
            ctx.out.warn(w);
        }

        let folder_placeholder = match &plan {
            Some(pl) => Some(pl.placeholder_index().context("构造容器索引失败")?),
            None => None,
        };
        let opts = EncryptOptions {
            filename: match name_mode {
                NameMode::Plain => None,
                NameMode::Encrypt | NameMode::KeepExt => Some(name.clone()),
            },
            preserve_extension: name_mode == NameMode::KeepExt,
            compress,
            zstd_level: level,
            chunk_size: chunk_u32,
            cipher: cipher.id(),
            argon2: params,
            write_content_hash: true,
            thumbnail: prepared.thumbnail.clone(),
            media_meta: prepared.media_meta.clone(),
            moov_cache: prepared.moov_cache.clone(),
            folder_index: folder_placeholder,
            slot_directory: slot_dir.clone(),
            public_keys: public_keys.clone(),
            reserve_key_access: false,
        };

        let plain_len = match &plan {
            Some(pl) => pl.total_size,
            None => meta.len(),
        };
        // 进度条按**明文**字节走。回调在加密线程内同步调用，
        // 所以里面只做一次 set_position——indicatif 自己会限流重绘，
        // 在这里再加判断反而会让进度条卡顿。
        let bar = Progress::new(ctx.out.wants_progress(), plain_len, &format!("加密 {}", name));
        // 父目录不存在时 AtomicWriter 会建好（--output-dir 指向新目录是常见用法）
        let mut writer = omy_core::fsatomic::AtomicWriter::create(&out_path)?;
        let streamed = {
            let mut cb = |done: u64, _total: u64| bar.set(done);
            match &plan {
                Some(pl) => {
                    let mut reader = pl.reader();
                    let hashes = reader.hashes();
                    omy_core::file::encrypt_stream(
                        &mut reader,
                        plain_len,
                        &keks,
                        &vault_salt,
                        &opts,
                        &RandomMaterial::generate(),
                        &mut writer,
                        Some(&mut cb),
                        Some(&mut || Ok(pl.finish(&hashes.borrow())?.encode())),
                    )?
                }
                None => {
                    let f = std::fs::File::open(p)
                        .with_context(|| format!("读取 {} 失败", p.display()))?;
                    let mut input = std::io::BufReader::with_capacity(1 << 20, f);
                    omy_core::file::encrypt_stream(
                        &mut input,
                        plain_len,
                        &keks,
                        &vault_salt,
                        &opts,
                        &RandomMaterial::generate(),
                        &mut writer,
                        Some(&mut cb),
                        None,
                    )?
                }
            }
        };
        writer.commit()?;
        if let Ok(real) = out_path.canonicalize() {
            written.insert(real);
        }
        // 必须在打印结果之前清掉，否则进度条残留会和成功信息挤在一行
        bar.finish();

        total_in += plain_len;
        total_out += streamed.len;

        ctx.out.success(&format!(
            "{} {} → {}（{} → {}）",
            t("ok.encrypted"),
            p.display(),
            out_path.display(),
            human_bytes(plain_len),
            human_bytes(streamed.len)
        ));

        results.push(json!({
            "input": p.display().to_string(),
            "output": out_path.display().to_string(),
            "plaintext_size": plain_len,
            "encrypted_size": streamed.len,
            "skipped": skipped_json(plan.as_ref().map_or(&[], |pl| &pl.skipped)),
        }));

        // 处置原文件前先校验加密产物可解密——绝不能先删后验
        if original.needs_confirm() {
            verify_then_handle(ctx, p, &out_path, &keks, original)?;
        }
    }

    ctx.out.result(
        "",
        &json!({
            "files": results,
            "total_plaintext": total_in,
            "total_encrypted": total_out,
            "kdf_profile": profile.name(),
        }),
    );
    Ok(())
}

/// 构造与单文件路径一致的加密选项。
///
/// 抽出来是为了让树形模式与容器模式**用同一份选项**：算法、分块、KDF 参数
/// 若两条路径各写一遍，哪天改了 cipher 默认值只改一处，同一个命令的两种
/// 模式会产出不同格式的文件。
///
/// `filename` 与媒体附加信息不在这里——前者由每个文件自己决定，
/// 后者只对单文件有意义。
fn opts_base(
    name_mode: NameMode,
    compress: bool,
    level: i32,
    chunk_u32: u32,
    cipher: Cipher,
    params: omy_core::crypto::Argon2Params,
    slot_directory: Option<Vec<u8>>,
) -> EncryptOptions {
    EncryptOptions {
        filename: None,
        preserve_extension: name_mode == NameMode::KeepExt,
        compress,
        zstd_level: level,
        chunk_size: chunk_u32,
        cipher: cipher.id(),
        argon2: params,
        write_content_hash: true,
        slot_directory,
        ..EncryptOptions::default()
    }
}

/// 树形模式加密一个目录。
///
/// 返回 `(明文字节数, 密文字节数, JSON 结果)`。
fn encrypt_as_tree(
    ctx: &Ctx<'_>,
    root: &Path,
    a: &Args,
    keks: &[Kek],
    vault_salt: &[u8; 16],
    opts: &EncryptOptions,
    original: OriginalAction,
) -> Result<(u64, u64, serde_json::Value)> {
    // 泄露的元数据必须在**动手之前**告知，不是事后报告。
    // 用户看到「已加密完成，顺便说一下别人能数出你有多少文件」时，
    // 原目录可能已经删了
    ctx.out.warn(omy_core::tree::TreeReport::leak_notice());

    let out_parent = tree_out_parent(root, a);
    std::fs::create_dir_all(&out_parent)
        .with_context(|| format!("创建输出目录 {} 失败", out_parent.display()))?;

    let mut total_in = 0u64;
    let mut on_file = |name: &str, size: u64| {
        ctx.out.trace(&format!("  文件 {} （{}）", name, human_bytes(size)));
    };

    // 逐个文件生成媒体附加信息。选项由 `a` 现算，而不是从外面多传一个
    // 参数进来——那会让本函数的参数数量超出 clippy 上限，而加 allow
    // 等于把「参数太多」这个真实信号关掉。
    let prep_opts = build_prepare_options(a)?;
    // 警告只在 trace 级别输出：一棵树里非媒体文件是多数，逐个报
    // 「不是媒体」会把有用输出冲掉；而真正的探测故障仍然要能查到，
    // 所以不是直接丢弃。
    let mut on_media = |data: &[u8], name: &str| {
        let p = omy_media::prepare(data, &prep_opts);
        for w in &p.warnings {
            ctx.out.trace(&format!("  媒体 {name}：{w}"));
        }
        (p.thumbnail, p.media_meta, p.moov_cache)
    };

    let rep = omy_core::tree::encrypt_tree_with_media(
        root,
        &out_parent,
        keks,
        vault_salt,
        opts,
        Some(&mut on_file),
        Some(&mut on_media),
    )
    .with_context(|| format!("树形加密 {} 失败", root.display()))?;

    // 跳过的条目逐条报出来，与容器模式同样处理：静默丢弃会让用户
    // 以为整个目录都加密了
    for sk in &rep.skipped {
        ctx.out.warn(&format!("跳过 {}：{}", sk.path, skip_why(sk.reason)));
    }

    // 超长目录名有运维含义：这些目录一旦丢了边车文件就认不出原名
    if rep.long_names > 0 {
        ctx.out.warn(&format!(
            "{} 个目录名过长，已截断并在目录内写入名称文件。\n\
             删掉那个文件会导致目录名无法还原；如需避免，请缩短目录名。",
            rep.long_names
        ));
    }

    // 统计明文与密文体积。逐个文件加密，密文总量要遍历产物才知道
    for_each_file(root, &mut |sz| total_in = total_in.saturating_add(sz));
    let mut total_out = 0u64;
    for_each_file(&rep.root, &mut |sz| total_out = total_out.saturating_add(sz));
    let count = rep.files;

    ctx.out.success(&format!(
        "{} {} → {}（{} 个文件、{} 个目录，{} → {}）",
        t("ok.encrypted"),
        root.display(),
        rep.root.display(),
        count,
        rep.dirs,
        human_bytes(total_in),
        human_bytes(total_out)
    ));

    // 原文件处置：树形模式无法用「解密一次比对字节」那套校验——
    // 那是针对单个密文文件的。这里改为逐个文件校验整棵树
    if original.needs_confirm() {
        verify_tree_then_handle(ctx, root, &rep.root, keks, vault_salt, opts.cipher, original)?;
    }

    Ok((
        total_in,
        total_out,
        json!({
            "input": root.display().to_string(),
            "output": rep.root.display().to_string(),
            "mode": "tree",
            "files": count,
            "dirs": rep.dirs,
            "long_names": rep.long_names,
            "plaintext_size": total_in,
            "encrypted_size": total_out,
            "skipped": skipped_json(&rep.skipped),
        }),
    ))
}

/// 树形模式的原件处置：先把整棵树解开比对，再动原件。
///
/// 不能复用 [`verify_then_handle`]：那个函数解一份密文字节与一个原文件比对，
/// 而树形模式是多对多。**校验必须逐个文件比对内容**——只数文件个数的话，
/// 内容串位（最难查的那种缺陷）会被放过，而此时原目录已经删了。
fn verify_tree_then_handle(
    ctx: &Ctx<'_>,
    orig: &Path,
    enc_root: &Path,
    keks: &[Kek],
    vault_salt: &[u8; 16],
    cipher: omy_core::crypto::CipherId,
    action: OriginalAction,
) -> Result<()> {
    let warn = match action {
        OriginalAction::Trash => t("warn.trash_original"),
        _ => t("warn.delete_original"),
    };
    if !ctx.out.confirm(&format!("{warn}\n{}", t("prompt.confirm")), ctx.assume_yes) {
        ctx.out.info(t("msg.cancelled"));
        return Ok(());
    }

    refuse_if_problems(orig, &omy_core::original::verify_tree(
        enc_root, orig, keks, vault_salt, cipher,
    )?)?;

    match action {
        OriginalAction::Trash => {
            move_original_to_trash(orig)?;
            ctx.out.info(&format!("已移到回收站 {}", orig.display()));
        }
        OriginalAction::Delete => {
            std::fs::remove_dir_all(orig)
                .with_context(|| format!("删除 {} 失败", orig.display()))?;
            ctx.out.info(&format!("已删除原目录 {}", orig.display()));
        }
        OriginalAction::Keep => {}
    }
    Ok(())
}

/// 遍历目录下所有文件，把每个文件的大小交给回调。
fn for_each_file(root: &Path, cb: &mut dyn FnMut(u64)) {
    let Ok(rd) = std::fs::read_dir(root) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            for_each_file(&p, cb);
        } else if let Ok(md) = p.metadata() {
            cb(md.len());
        }
    }
}

/// 跳过原因的中文说明。
///
/// 与容器模式共用：同一个原因在两种模式下说法不一致，用户会以为是两回事。
fn skip_why(reason: SkipReason) -> &'static str {
    match reason {
        // 只有树形模式会报这个了：容器模式把链接存进索引，不再跳过。
        // 说清是「这个模式」而不是「omy」不支持，否则用户不知道换个
        // 模式就能保留。
        SkipReason::Symlink => "树形模式存不下符号链接，改用 --mode container 可保留",
        SkipReason::NotRegular => "非常规文件（设备/管道/套接字）",
        SkipReason::Unreadable => "读取失败（权限不足，或文件正被占用）",
        SkipReason::TooDeep => "目录层级超过上限",
    }
}

/// 把目录打包成容器的明文载荷。
///
/// 遍历逻辑本身在 `omy_core::pack`——GUI 也要做文件夹加密，
/// 两个入口必须产出**完全一样**的容器。这里只负责把结果讲给用户听。
///
/// 返回 `(载荷字节, 索引编码, 根目录名)`。
fn build_container(ctx: &Ctx<'_>, root: &Path) -> Result<omy_core::pack::PackPlan> {
    // 只规划（遍历取大小），内容在加密时按块流式读取
    let plan = omy_core::pack::plan_folder(root)
        .with_context(|| format!("打包 {} 失败", root.display()))?;

    // 跳过的条目必须逐条报出来。静默丢弃最坏的后果是：用户以为整个
    // 目录都加密了，删掉原件，解密时才发现少东西
    for sk in &plan.skipped {
        ctx.out.warn(&format!("跳过 {}：{}", sk.path, skip_why(sk.reason)));
    }

    let entries = plan.file_count + plan.dir_count + plan.link_count;
    if entries > omy_core::container::RECOMMENDED_MAX_ENTRIES {
        ctx.out.warn(&format!(
            "容器含 {} 个条目，超过建议上限 {}。\n\
             大容器修改任一文件都需重写整包，建议改用 --mode tree。",
            entries,
            omy_core::container::RECOMMENDED_MAX_ENTRIES
        ));
    }

    // 链接数只在真有链接时才说。绝大多数目录不含链接，无条件加一句
    // 「0 个符号链接」只是噪音，还会让人以为这里有什么要注意的
    let links = if plan.link_count > 0 {
        format!("、{} 个符号链接", plan.link_count)
    } else {
        String::new()
    };
    ctx.out.detail(&format!(
        "容器：{} 个文件、{} 个目录{}，载荷 {}",
        plan.file_count,
        plan.dir_count,
        links,
        human_bytes(plan.total_size)
    ));

    Ok(plan)
}

/// 一个输入与它的输出。
struct Job {
    /// 实际使用的输入路径，见 [`real_input`]。
    input: PathBuf,
    /// 密文文件；树形模式下是输出根目录的父目录。
    output: PathBuf,
}

/// 算出每个输入的输出路径，并在动手之前拦下会丢数据的组合。
///
/// # Errors
///
/// - 输入不存在
/// - 两个输入得到同一个输出：后写的会盖掉先写的，而先写的原件可能已经删了
/// - 输出已存在且没有 `--force`
/// - 输出落在要被处置的输入目录里面，或树形模式的输出落在输入目录里面
fn plan_outputs(a: &Args, original: OriginalAction) -> Result<Vec<Job>> {
    let mut jobs: Vec<Job> = Vec::with_capacity(a.paths.len());
    for raw in &a.paths {
        let input = real_input(raw)?;
        let is_dir = input.is_dir();
        let tree = is_dir && a.mode == DirMode::Tree;
        let output = if tree { tree_out_parent(&input, a) } else { resolve_output(&input, a, is_dir) };

        if is_dir
            && (tree || original.needs_confirm())
            && omy_core::original::output_inside_input(&input, &output)
        {
            if tree {
                // 边遍历边往里写，会把自己刚产出的密文再加密一层，没有尽头
                bail!("输出目录 {} 在要加密的 {} 里面，请换一个位置", output.display(), input.display());
            }
            bail!(
                "密文会写到 {}，在要删除的 {} 里面，删原件会把密文一起删掉。\n\
                 请用 -o 或 --output-dir 指定目录外的位置，或改用 --original keep。",
                output.display(),
                input.display()
            );
        }
        // 树形模式的根目录名是随机密文，多个输入放进同一个父目录不会相撞
        if !tree {
            if let Some(other) = jobs.iter().find(|j| j.output == output) {
                bail!(
                    "{} 与 {} 都会写到 {}，后一个会覆盖前一个；请分开加密到不同目录",
                    other.input.display(),
                    input.display(),
                    output.display()
                );
            }
            if !a.force && output.exists() {
                return Err(output_exists(&output));
            }
        }
        jobs.push(Job { input, output });
    }
    Ok(jobs)
}

fn output_exists(p: &Path) -> anyhow::Error {
    anyhow::anyhow!("{} 已存在；确认要覆盖请加 --force", p.display())
}

/// 把没有名字的输入（`.`、`..`、`photos/..`）换成真实路径，其余原样返回。
///
/// 不换的话 `omy encrypt .` 取不到目录名也取不到父目录，产物会叫
/// `folder.omy` 并写进正被加密的目录里。
fn real_input(p: &Path) -> Result<PathBuf> {
    if p.file_name().is_some() {
        return Ok(p.to_path_buf());
    }
    let real = p.canonicalize().with_context(|| format!("无法访问 {}", p.display()))?;
    // Windows 的 canonicalize 给出 `\\?\C:\…`，原样显示给用户没人认得
    match real.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(s) if !s.starts_with("UNC") => Ok(PathBuf::from(s)),
        _ => Ok(real),
    }
}

/// 树形模式的输出父目录：指定了就用指定的，否则与原目录同级。
///
/// `-o` 在树形模式下的语义是「输出根目录的父目录」而不是文件名——树形模式
/// 产出的是目录，不是单个文件。
fn tree_out_parent(root: &Path, a: &Args) -> PathBuf {
    a.output_dir
        .clone()
        .or_else(|| a.output.clone())
        .unwrap_or_else(|| root.parent().unwrap_or_else(|| Path::new(".")).to_path_buf())
}

/// 单文件与容器模式的输出路径。
fn resolve_output(input: &Path, a: &Args, is_dir: bool) -> PathBuf {
    if let Some(o) = &a.output {
        return o.clone();
    }
    let base = match input.file_name() {
        Some(s) => format!("{}.omy", s.to_string_lossy()),
        // 只有文件系统根目录会走到这里
        None if is_dir => String::from("folder.omy"),
        None => String::from(".omy"),
    };
    match &a.output_dir {
        Some(d) => d.join(base),
        None => input.parent().unwrap_or_else(|| Path::new(".")).join(base),
    }
}

/// 跳过的条目写进 `--json` 结果。
///
/// `--json` 会关掉终端警告，不写进结果的话脚本完全不知道有文件没加密进去。
fn skipped_json(skipped: &[omy_core::pack::SkippedEntry]) -> serde_json::Value {
    skipped
        .iter()
        .map(|s| json!({ "path": s.path, "reason": s.reason.code() }))
        .collect()
}

/// 有任何一项没加密进去或对不上，就保留原件并报错退出。
fn refuse_if_problems(orig: &Path, problems: &[omy_core::original::Problem]) -> Result<()> {
    use omy_core::original::ProblemKind;
    if problems.is_empty() {
        return Ok(());
    }
    let list = problems
        .iter()
        .take(10)
        .map(|p| {
            let why = match p.kind {
                ProblemKind::NotEncrypted => "没有加密进去",
                ProblemKind::Differs => "与密文不一致（加密期间被改动过？）",
            };
            let name = if p.path.is_empty() { orig.display().to_string() } else { p.path.clone() };
            format!("  {name}：{why}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let more = if problems.len() > 10 { "\n  …" } else { "" };
    bail!(
        "密文已写好，但有 {} 项无法从密文取回，已保留原件 {}\n{list}{more}",
        problems.len(),
        orig.display()
    )
}

/// 校验加密产物可解密后再处置原文件。
///
/// 顺序至关重要：先验证再动原件。反之一旦加密有问题，原文件已经没了。
/// 回收站虽然可还原，也一样先验——不能指望用户去回收站里捞。
fn verify_then_handle(
    ctx: &Ctx<'_>,
    orig: &Path,
    enc: &Path,
    keks: &[Kek],
    action: OriginalAction,
) -> Result<()> {
    // 两种处置的后果差别很大，提示语必须分开：
    // 回收站可还原，永久删除不可撤销，用同一句话会误导用户
    let warn = match action {
        OriginalAction::Trash => t("warn.trash_original"),
        _ => t("warn.delete_original"),
    };
    if !ctx.out.confirm(&format!("{warn}\n{}", t("prompt.confirm")), ctx.assume_yes) {
        ctx.out.info(t("msg.cancelled"));
        return Ok(());
    }

    // 真解密一次并比对内容，而不是只检查文件存在
    refuse_if_problems(orig, &omy_core::original::verify_file(enc, orig, keks)?)?;

    match action {
        // 回收站对文件和目录是同一个入口，不必像永久删除那样自己分流
        OriginalAction::Trash => {
            move_original_to_trash(orig)?;
            ctx.out.info(&format!("已移到回收站 {}", orig.display()));
        }
        // remove_file 对目录一律失败，而 container 模式加密的正是目录：
        // 不分流会让「加密文件夹后删原件」静默失效
        OriginalAction::Delete => {
            if orig.is_dir() {
                std::fs::remove_dir_all(orig)
            } else {
                std::fs::remove_file(orig)
            }
            .with_context(|| format!("删除 {} 失败", orig.display()))?;
            ctx.out.info(&format!("已删除原文件 {}", orig.display()));
        }
        OriginalAction::Keep => {}
    }
    Ok(())
}

/// 从已有的 omy 文件读出 vault salt 与 KDF 参数，用于 `--vault`。
///
/// 传目录时取其中第一个可解析的文件——同一库内这些参数本就一致，
/// 取哪个都一样。传文件时直接读它。
///
/// 只读文件开头一小段：头部就在最前面，为了取 16 字节的盐
/// 去读一个 800 MB 的视频没有道理。
fn read_vault_params(p: &Path) -> Result<([u8; 16], omy_core::crypto::Argon2Params)> {
    if p.is_file() {
        let bytes = read_header_prefix(p)?;
        let h = omy_core::file::peek_header(&bytes)
            .with_context(|| format!("{} 不是可识别的 omy 文件", p.display()))?;
        return Ok((h.vault_salt, h.argon2_params()));
    }

    if !p.is_dir() {
        bail!("{} 不存在", p.display());
    }

    // 目录：收集其中出现的所有不同的 vault，而不是取第一个。
    //
    // 一个文件夹里混着多个库是常态（分批加密、从别处拷进来的文件）。
    // 若静默取第一个，用户以为加入了 A 库、实际进了 B 库，
    // 而且直到换台机器用另一个密码打不开时才会发现。
    // 这种错误必须在加密前就拦下来。
    let mut found: Vec<([u8; 16], omy_core::crypto::Argon2Params)> = Vec::new();
    let mut sample: Vec<PathBuf> = Vec::new();

    let mut entries: Vec<PathBuf> = std::fs::read_dir(p)
        .with_context(|| format!("无法读取目录 {}", p.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|q| q.is_file())
        .collect();
    entries.sort();

    for c in &entries {
        let Ok(bytes) = read_header_prefix(c) else {
            continue;
        };
        let Ok(h) = omy_core::file::peek_header(&bytes) else {
            continue;
        };
        if !found.iter().any(|(s, _)| *s == h.vault_salt) {
            found.push((h.vault_salt, h.argon2_params()));
            sample.push(c.clone());
        }
    }

    match found.len() {
        0 => bail!(
            "{} 中没有可识别的 omy 文件，无法取得 vault salt",
            p.display()
        ),
        1 => Ok(found.swap_remove(0)),
        n => {
            // 列出每个库的一个代表文件，用户据此改成指定具体文件
            let list = sample
                .iter()
                .take(4)
                .map(|q| format!("  --vault {}", q.display()))
                .collect::<Vec<_>>()
                .join("\n");
            bail!(
                "{} 中存在 {n} 个不同的库，无法确定要加入哪一个。\n\
                 请改为指定具体文件，例如：\n{list}",
                p.display()
            )
        }
    }
}
/// 只读文件开头的头部区域。
fn read_header_prefix(p: &Path) -> Result<Vec<u8>> {
    // 4 KiB 足够覆盖固定头与 slot 区；peek_header 只需要固定头
    omy_core::scan::read_prefix(p, 4096).with_context(|| format!("无法打开 {}", p.display()))
}
