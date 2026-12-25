//! `omy decrypt`：解密文件。

use super::Ctx;
use crate::i18n::t;
use crate::output::human_bytes;
use crate::password::{PasswordSource, read_password};
use anyhow::{Context as _, Result, bail};
use clap::Args as ClapArgs;
use omy_core::crypto::Kek;
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};

/// `decrypt` 的参数。
#[derive(Debug, ClapArgs)]
pub struct Args {
    /// 待解密的 .omy 文件
    #[arg(required = true)]
    pub files: Vec<PathBuf>,

    /// 输出路径（单个输入时有效）
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// 批量输出目录
    #[arg(long, value_name = "DIR")]
    pub output_dir: Option<PathBuf>,

    /// 覆盖已存在的文件（默认报错）
    #[arg(long)]
    pub force: bool,

    /// 输出到标准输出
    #[arg(long, conflicts_with_all = ["output", "output_dir"])]
    pub stdout: bool,

    /// 只校验不写出
    #[arg(long)]
    pub verify_only: bool,

    /// 缺片时输出可用部分，读不出来的地方填零
    #[arg(long)]
    pub ignore_missing_shards: bool,

    /// 从环境变量读取密码（传变量名）
    #[arg(long, value_name = "VAR")]
    pub password_env: Option<String>,

    /// 从文件读取密码
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,

    /// 从标准输入读取密码
    #[arg(long)]
    pub password_stdin: bool,

    /// 使用本机已保存私钥的指纹，可重复；可与显式密码来源一起尝试
    #[arg(long, conflicts_with = "device")]
    pub private_key: Vec<String>,

    /// 用这台机器上的设备密钥解锁，不输密码（需要系统生物识别确认）
    ///
    /// 要求先用 `omy key device <文件> add` 挂过。
    #[arg(long, conflicts_with_all = ["password_env", "password_file", "password_stdin"])]
    pub device: bool,
}

/// 从这台机器的 OS 密钥库取出设备密钥，派生成 KEK。
///
/// 会弹 Windows Hello / Touch ID。失败原因要分清：没挂过、这台机器不支持、
/// 用户取消——三者的处置方式完全不同，混成一句「解锁失败」会让用户无从下手。
fn device_kek(vault_salt: &[u8; 16]) -> Result<Kek> {
    let p = omy_secret::device_protector("omy").map_err(|e| {
        anyhow::anyhow!(
            "这台机器上用不了设备密钥：{e}\n\n\
             Windows 需要 TPM 2.0 与 Windows Hello；macOS 需要已签名应用与 Touch ID。"
        )
    })?;
    let id = omy_core::devicekey::slot_id(vault_salt);
    let bio = p.name().to_owned();
    let secret = match omy_secret::Protector::retrieve(&p, &id) {
        Ok(k) => k,
        Err(omy_secret::Error::NotFound) => {
            bail!(
                "这台机器上没有为该文件所属的库保管设备密钥。\n\n\
                 先用 `omy key device <文件> add` 挂上，或改用密码解锁。"
            )
        }
        Err(omy_secret::Error::UserCancelled) => bail!("已取消{bio}确认"),
        Err(e) => bail!("取出设备密钥失败：{e}"),
    };
    Ok(omy_core::devicekey::kek_from_secret(&secret, vault_salt))
}

/// 执行 `decrypt`。
///
/// # Errors
///
/// 读取失败、密码不匹配、认证失败或写出失败时返回错误。文件夹里只有个别文件
/// 损坏时其余的照常还原，最后仍以「损坏」报错。
pub fn run(ctx: &Ctx<'_>, a: &Args) -> Result<()> {
    if a.output.is_some() && a.files.len() > 1 {
        bail!("-o/--output 只能用于单个输入；多个输入请用 --output-dir");
    }

    let private = super::file_keys::private_keys(ctx, &a.private_key)?;
    let src = PasswordSource { env: a.password_env.clone(), file: a.password_file.clone(), stdin: a.password_stdin };
    src.validate()?;
    let pw = zeroize::Zeroizing::new(if a.device || (!private.is_empty() && src.is_interactive()) {
        Vec::new()
    } else { read_password(&src, t("prompt.password"), false)? });

    let mut results = Vec::new();
    let mut outputs = super::outputs::Outputs::new(a.force);
    let mut damaged = 0usize;

    for f in &a.files {
        // 树形模式的产物是**目录**，不是单个 .omy 文件。不先分流的话
        // open_input 会拿目录去读，得到一个「拒绝访问」之类的
        // IO 错误——用户完全无法从中看出「这是树形加密的目录」
        if f.is_dir() {
            let (one, bad) = decrypt_as_tree(ctx, f, a, &pw, &private, &mut outputs)?;
            results.push(one);
            damaged = damaged.saturating_add(bad);
            continue;
        }

        let Input { head: data, source, missing } = open_input(ctx, f, a.ignore_missing_shards)?;
        let h = omy_core::file::peek_header(&data)?;

        // 每个文件的 vault_salt 可能不同，故按文件派生 KEK。
        // 同一 salt 的多个文件由 SessionKeys 缓存复用（见 scan 命令）。
        let keks = if a.device { vec![device_kek(&h.vault_salt)?] }
            else if !pw.is_empty() { vec![Kek::from_password(&pw, &h.vault_salt, h.argon2_params())?] }
            else { Vec::new() };
        let opened = omy_core::file::open_with_keys(&data, &keks, &private)?;

        if opened.is_container() {
            let idx = opened.folder_index()?;
            if a.verify_only {
                // 校验 = 全部块认证 + 内容哈希，不必留下明文
                omy_core::source::decrypt_to_sink(&*source, &opened, &mut |_| Ok(()), None)?;
                ctx.out.success(&format!(
                    "{} {}（容器，{} 个条目）",
                    t("ok.verified"),
                    f.display(),
                    idx.entries.len()
                ));
                results.push(json!({
                    "input": f.display().to_string(),
                    "verified": true,
                    "container": true,
                    "entries": idx.entries.len(),
                }));
                continue;
            }
            let target = container_target(f, a)?;
            let root = omy_core::unpack::container_root(&idx, &target);
            outputs.claim(f, &root)?;
            let (report, bad) = extract_container(ctx, &idx, &*source, &opened, &target)?;
            outputs.done(&root);
            results.push(report);
            // 加了 --ignore-missing-shards 就是明说可以不全，缺的已经列出来了
            if missing.is_empty() {
                damaged = damaged.saturating_add(bad);
            }
            continue;
        }

        let size = opened.header.plaintext_size;

        if a.verify_only {
            omy_core::source::decrypt_to_sink(&*source, &opened, &mut |_| Ok(()), None)?;
            ctx.out.success(&format!(
                "{} {}（{}）",
                t("ok.verified"),
                f.display(),
                human_bytes(size)
            ));
            results.push(json!({
                "input": f.display().to_string(),
                "verified": true,
                "plaintext_size": size,
            }));
            continue;
        }

        if a.stdout {
            let mut out = std::io::stdout().lock();
            let lost = write_plain(&*source, &opened, &missing, &mut |b| {
                out.write_all(b).map_err(omy_core::Error::Io)
            })
            .context("解密到标准输出失败")?;
            report_lost(ctx, f, &lost);
            continue;
        }

        let name = opened.filename().unwrap_or_else(|_| {
            // 无文件名 TLV 时，去掉 .omy 后缀（与分片序号）作为回退
            super::shard::base_of(f)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| String::from("decrypted"))
        });
        let out_path = resolve_output(f, &name, a)?;
        outputs.claim(f, &out_path)?;
        // 原子写：哈希校验通过才提交，失败时不留半个文件
        let mut writer = omy_core::fsatomic::AtomicWriter::create(&out_path)?;
        let lost = write_plain(&*source, &opened, &missing, &mut |b| writer.write_all(b))?;
        writer.commit()?;
        outputs.done(&out_path);
        report_lost(ctx, f, &lost);

        ctx.out.success(&format!(
            "{} {} → {}（{}）",
            t("ok.decrypted"),
            f.display(),
            out_path.display(),
            human_bytes(size)
        ));
        results.push(json!({
            "input": f.display().to_string(),
            "output": out_path.display().to_string(),
            "plaintext_size": size,
            "missing_shards": missing,
            "lost_ranges": lost.iter().map(|(at, len)| json!({"offset": at, "length": len})).collect::<Vec<_>>(),
        }));
    }

    ctx.out.result("", &json!({ "files": results }));
    if damaged > 0 {
        // 用 core 的错误类型以取得「损坏」的退出码：能救的都救出来了，但脚本
        // 不能把「少了几个文件」当成功
        return Err(anyhow::Error::new(omy_core::Error::ContentHashMismatch)
            .context(format!("{damaged} 个文件已损坏，没有还原；其余的都已写出")));
    }
    Ok(())
}

/// 一个待解密的输入。
struct Input {
    head: Vec<u8>,
    source: Box<dyn omy_core::source::BlockSource>,
    /// 缺了哪几片；整文件恒为空。
    missing: Vec<u32>,
}

/// 打开一个输入：指定的文件在就用它，没有才去找同名分片。
///
/// 顺序不能反过来。切分之后又重新加密过的话，旁边的旧分片还在，先看分片就会
/// 解出旧内容，而用户指定的那个文件碰都没碰。
///
/// 普通文件只读头部，载荷按窗口从磁盘解密：原来整个密文读进内存再整份解密，
/// 几 GB 的文件峰值内存是文件大小的两倍以上。
fn open_input(ctx: &Ctx<'_>, f: &Path, ignore_missing: bool) -> Result<Input> {
    let read_err = || format!("读取 {} 失败", f.display());
    if f.exists() {
        use std::io::Read as _;
        let mut magic = Vec::new();
        std::fs::File::open(f)
            .and_then(|h| h.take(8).read_to_end(&mut magic))
            .with_context(read_err)?;
        if magic != omy_core::MAGIC_SHARD {
            return Ok(Input {
                head: omy_core::scan::read_header_area(f).with_context(read_err)?,
                source: Box::new(omy_core::source::LocalFileSource::open(f)?),
                missing: Vec::new(),
            });
        }
    } else if !has_shards(f) {
        // 说「找不到文件」而不是「找不到分片」：多半只是路径打错了
        std::fs::metadata(f).with_context(read_err)?;
    }

    let src = omy_core::shard::ShardSource::new(super::shard::load_parts(ctx, f)?)?;
    let missing = src.missing().to_vec();
    if !missing.is_empty() {
        let total = src.total();
        if !ignore_missing {
            return Err(omy_core::Error::MissingShards { missing, total }.into());
        }
        ctx.out.warn(&format!(
            "{} 共 {total} 片，缺第 {} 片；读不出来的部分会用零填上",
            f.display(),
            missing.iter().map(u32::to_string).collect::<Vec<_>>().join("、")
        ));
    }
    Ok(Input { head: src.head().to_vec(), source: Box::new(src), missing })
}

/// `f` 旁边有没有 `f.NNN`。
fn has_shards(f: &Path) -> bool {
    !super::shard::shard_files(f).unwrap_or_default().is_empty()
}

/// 写出明文，返回没能还原、已填零的明文区间。
///
/// 不缺片时仍走完整校验：那种情况下读不出来就是文件坏了，必须失败。
fn write_plain(
    source: &dyn omy_core::source::BlockSource,
    opened: &omy_core::file::OpenedFile,
    missing: &[u32],
    sink: &mut dyn FnMut(&[u8]) -> omy_core::Result<()>,
) -> omy_core::Result<Vec<(u64, u64)>> {
    if missing.is_empty() {
        omy_core::source::decrypt_to_sink(source, opened, sink, None)?;
        return Ok(Vec::new());
    }
    omy_core::source::decrypt_salvage(source, opened, sink)
}

fn report_lost(ctx: &Ctx<'_>, f: &Path, lost: &[(u64, u64)]) {
    if lost.is_empty() {
        return;
    }
    let total = lost.iter().fold(0u64, |n, (_, len)| n.saturating_add(*len));
    ctx.out.warn(&format!(
        "{} 有 {} 处共 {} 没能还原，已填零：",
        f.display(),
        lost.len(),
        human_bytes(total)
    ));
    for (at, len) in lost.iter().take(10) {
        ctx.out.info(&format!("  偏移 {at} 起 {}", human_bytes(*len)));
    }
}

/// 解密单文件时的输出路径。
fn resolve_output(input: &Path, name: &str, a: &Args) -> Result<PathBuf> {
    if let Some(o) = &a.output {
        return Ok(o.clone());
    }
    let dir = if let Some(d) = &a.output_dir {
        std::fs::create_dir_all(d)
            .with_context(|| format!("创建输出目录 {} 失败", d.display()))?;
        d.clone()
    } else {
        input.parent().unwrap_or_else(|| Path::new(".")).to_path_buf()
    };
    Ok(dir.join(omy_core::unpack::sanitize_filename(name)))
}

/// 容器解开到哪个目录。
fn container_target(input: &Path, a: &Args) -> Result<PathBuf> {
    if let Some(o) = &a.output {
        return Ok(o.clone());
    }
    if let Some(d) = &a.output_dir {
        return Ok(d.clone());
    }
    Ok(input.parent().unwrap_or_else(|| Path::new(".")).to_path_buf())
}

/// 解开一棵树形加密的目录。
///
/// # 为什么要先去树里找一个文件
///
/// 单个 `.omy` 文件的头部自带 `vault_salt` 与 KDF 参数，可以直接派生 KEK。
/// 但树形模式的根是一个**目录**——目录没有头部。而目录名的解密又必须先有
/// KEK，于是形成了鸡生蛋问题。
///
/// 解法是从树里任意一个 `.omy` 文件的头部取参数：同一个 vault 内这些参数
/// 本就一致（`--vault` 的语义就是复用它们），取哪个都一样。
fn decrypt_as_tree(
    ctx: &Ctx<'_>,
    root: &Path,
    a: &Args,
    pw: &[u8],
    private: &[omy_core::asymmetric::PrivateKey],
    outputs: &mut super::outputs::Outputs,
) -> Result<(serde_json::Value, usize)> {
    let (salt, cipher, params) = super::file_keys::object_params(root)?;
    let keks = if a.device { vec![device_kek(&salt)?] }
        else if !pw.is_empty() { vec![Kek::from_password(pw, &salt, params)?] }
        else { Vec::new() };

    if a.verify_only {
        let rep = omy_core::tree::verify_tree_with_keys(root, &keks, private, &salt, cipher)?;
        report_tree_failures(ctx, &rep);
        if rep.failed.is_empty() {
            ctx.out.success(&format!(
                "{} {}（树形，{} 个文件、{} 个目录）",
                t("ok.verified"),
                root.display(),
                rep.files,
                rep.dirs
            ));
        }
        return Ok((
            json!({
                "input": root.display().to_string(),
                "verified": rep.failed.is_empty(),
                "mode": "tree",
                "files": rep.files,
                "dirs": rep.dirs,
                "failed": tree_failures_json(&rep),
            }),
            rep.failed.len(),
        ));
    }

    let target = container_target(root, a)?;
    std::fs::create_dir_all(&target)
        .with_context(|| format!("创建输出目录 {} 失败", target.display()))?;
    let dest = omy_core::tree::decrypted_root(root, &target, &keks, private, &salt, cipher)
        .with_context(|| format!("解开 {} 失败", root.display()))?;
    outputs.claim(root, &dest)?;

    let mut on_file = |name: &str, size: u64| {
        ctx.out.trace(&format!("  文件 {} （{}）", name, human_bytes(size)));
    };
    let rep = omy_core::tree::decrypt_tree_with_keys(
        root,
        &target,
        &keks,
        private,
        &salt,
        cipher,
        Some(&mut on_file),
    )
    .with_context(|| format!("解开 {} 失败", root.display()))?;

    outputs.done(&rep.root);

    for sk in &rep.skipped {
        ctx.out.warn(&format!("跳过 {}", sk.path));
    }
    report_adjusted(ctx, &rep.adjusted);
    report_tree_failures(ctx, &rep);

    ctx.out.success(&format!(
        "已解开到 {}：{} 个文件、{} 个目录",
        rep.root.display(),
        rep.files,
        rep.dirs
    ));

    let failed = rep.failed.len();
    Ok((
        json!({
            "input": root.display().to_string(),
            "output": rep.root.display().to_string(),
            "mode": "tree",
            "files": rep.files,
            "dirs": rep.dirs,
            "adjusted_names": rep.adjusted,
            "failed": tree_failures_json(&rep),
        }),
        failed,
    ))
}

fn report_tree_failures(ctx: &Ctx<'_>, rep: &omy_core::tree::TreeReport) {
    if rep.failed.is_empty() {
        return;
    }
    ctx.out.warn(&format!("{} 个文件已损坏：", rep.failed.len()));
    for (path, why) in rep.failed.iter().take(10) {
        ctx.out.info(&format!("  {}（{why}）", path.display()));
    }
    if rep.failed.len() > 10 {
        ctx.out.info(&format!("  （还有 {} 个，用 --json 查看完整列表）", rep.failed.len() - 10));
    }
}

fn tree_failures_json(rep: &omy_core::tree::TreeReport) -> Vec<serde_json::Value> {
    rep.failed
        .iter()
        .map(|(p, why)| json!({ "path": p.display().to_string(), "reason": why }))
        .collect()
}

/// 报告被改过的名字。
fn report_adjusted(ctx: &Ctx<'_>, adjusted: &[String]) {
    if adjusted.is_empty() {
        return;
    }
    ctx.out.warn(&format!("{} 个文件名因当前平台限制或重名被调整", adjusted.len()));
    for a in adjusted.iter().take(10) {
        ctx.out.detail(&format!("  {a}"));
    }
}

/// 把容器载荷展开到磁盘，并把结果展示给用户。
///
/// 落盘逻辑在 [`omy_core::unpack`]——路径逃逸防护与文件名兼容处理不能有
/// 两份实现（GUI 也要解容器）。这里只负责展示：人类可读的报告与 JSON 契约
/// 都是 CLI 的职责，不该进 core。
fn extract_container(
    ctx: &Ctx<'_>,
    idx: &omy_core::container::ContainerIndex,
    source: &dyn omy_core::source::BlockSource,
    opened: &omy_core::file::OpenedFile,
    target: &Path,
) -> Result<(serde_json::Value, usize)> {
    // 按条目区间从密文直接解密写盘，内存占用与容器大小无关
    let rep = omy_core::unpack::extract_container_with(
        idx,
        &mut |off, len| omy_core::source::read_source_range(source, opened, off, len),
        target,
    )?;

    // 同 encrypt：没有链接就不提，免得每次都多一句「0 个符号链接」
    let links = if rep.links > 0 {
        format!("、{} 个符号链接", rep.links)
    } else {
        String::new()
    };
    ctx.out.success(&format!(
        "已解开容器到 {}：{} 个文件、{} 个目录{}",
        rep.root.display(),
        rep.files,
        rep.dirs,
        links
    ));

    // 元数据还原报告：不支持的项必须明确报告（决策 N3）
    report_adjusted(ctx, &rep.adjusted);
    if !rep.skipped.is_empty() {
        ctx.out.warn(&format!("{} 个条目未还原：", rep.skipped.len()));
        for s in rep.skipped.iter().take(10) {
            ctx.out.info(&format!("  {}（{}）", s.path, skip_label(s.reason)));
        }
    }
    report_metadata(ctx, &rep.metadata);

    let bad = rep.skipped.iter().filter(|s| s.reason == omy_core::unpack::DAMAGED).count();
    let json = json!({
        "container": true,
        "root": rep.root.display().to_string(),
        "files": rep.files,
        "dirs": rep.dirs,
        "links": rep.links,
        "adjusted_names": rep.adjusted,
        "skipped": rep.skipped.iter().map(|s| json!({
            "path": s.path,
            "reason": s.reason,
        })).collect::<Vec<_>>(),
        "metadata": metadata_json(&rep.metadata),
    });
    Ok((json, bad))
}

/// 未还原原因的中文说明。
///
/// 与 `meta_item_label` 同一个道理：`reason` 是给 JSON 与翻译键用的稳定
/// 标识，直接显示给用户就成了「symlink」这种半英文。
fn skip_label(reason: &str) -> &'static str {
    match reason {
        // 容器里的链接条目没记目标。正常不会出现（container 层会拒收），
        // 只可能来自手工构造或损坏的容器
        "symlink_no_target" => "符号链接缺少目标",
        // 说清「指向容器外」而不只是「已拒绝」：用户要能判断这是不是
        // 自己当初有意建的链接，还是容器来路不正
        "symlink_escapes_root" => "符号链接指向容器外，已拒绝还原",
        omy_core::unpack::DAMAGED => "内容已损坏或不完整",
        _ => "未知原因",
    }
}

/// 展示元数据还原报告（文档 05 §4.4）。
///
/// 「平台不支持」和「尝试了但失败」分开报，因为对用户的含义不同：
/// 前者换台机器解开就能拿到，后者是这次的问题、重试可能就好。
/// 合并会让人要么以为文件坏了，要么放弃重试白丢元数据。
fn report_metadata(ctx: &Ctx<'_>, rep: &omy_core::restore::RestoreReport) {
    if !rep.unsupported.is_empty() {
        ctx.out.warn("部分元数据未能还原（当前平台限制）：");
        for (kind, n) in &rep.unsupported {
            // 必须是 info 而不是 detail：detail 只在 -v 下显示，
            // 而上一行的冒号已经承诺要列举。默认只看到标题的话，
            // 用户想知道的「未能还原什么」得加 -v 重跑一次才拿到——
            // 可这正是决策 N3 要求明确报告的那件事。
            // 列举也不会刷屏：项数上限就四个
            ctx.out
                .info(&format!("  {n} 个条目的{}", meta_item_label(*kind)));
        }
        // 这句不能省。少了它，用户以为元数据已经丢了，
        // 而实际上值一直在加密文件里，换个平台解开就能完整还原
        ctx.out
            .info("  完整元数据仍保存在加密文件中，在其他平台解开可还原更多项");
    }
    if !rep.failures.is_empty() {
        ctx.out
            .warn(&format!("{} 项元数据设置失败：", rep.failures.len()));
        // 同样用 info：这是需要用户自己处理的问题（文件被占用、权限
        // 不足），藏在 -v 后面等于没报
        for f in rep.failures.iter().take(10) {
            ctx.out
                .info(&format!("  {} 的 {}：{}", f.path, f.item, f.reason));
        }
        // 被截断时必须说清还剩多少：只显示前 10 条而不提总数，
        // 会让人以为问题就这么多
        if rep.failures.len() > 10 {
            ctx.out.info(&format!(
                "  （还有 {} 项，用 --json 查看完整列表）",
                rep.failures.len() - 10
            ));
        }
    }
}

/// 不支持项的中文说明。
///
/// 不直接用 `code()`：那是给 JSON 与翻译键用的稳定标识，
/// 直接显示给用户就成了「mode」「btime」这种看不懂的词。
fn meta_item_label(kind: omy_core::restore::UnsupportedKind) -> &'static str {
    use omy_core::restore::UnsupportedKind as U;
    match kind {
        U::Mode => "POSIX 权限位",
        U::Btime => "创建时间",
        U::Owner => "属主（uid/gid）",
        U::Xattr => "扩展属性",
        // 说清「这次不行」而不只是「符号链接」：用户看到光秃秃的
        // 「符号链接」不知道该做什么，而这一项恰好是开了开发者模式
        // 就能解决的
        U::Symlink => "符号链接（本机不允许创建）",
    }
}

/// 元数据报告的 JSON 形态。
///
/// `unsupported` 用对象数组而不是把 code 直接当键：条目数是数据不是键名，
/// 前者结构稳定、便于脚本遍历，后者每多一项就多一个字段。
fn metadata_json(rep: &omy_core::restore::RestoreReport) -> serde_json::Value {
    json!({
        "mtime_restored": rep.mtime_restored,
        "mode_restored": rep.mode_restored,
        "unsupported": rep.unsupported.iter().map(|(k, n)| json!({
            "item": k.code(),
            "count": n,
        })).collect::<Vec<_>>(),
        "failures": rep.failures.iter().map(|f| json!({
            "path": f.path,
            "item": f.item,
            "reason": f.reason,
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_labels_cover_known_reasons() {
        // reason 是 core 给的稳定代号，这里保证每个已知代号都有中文说明。
        // 漏一个的话界面上会显示「未知原因」，而原因其实是知道的
        assert_eq!(skip_label("symlink_no_target"), "符号链接缺少目标");
        assert_eq!(
            skip_label("symlink_escapes_root"),
            "符号链接指向容器外，已拒绝还原"
        );
        assert_ne!(skip_label(omy_core::unpack::DAMAGED), "未知原因");
    }

    #[test]
    fn every_unsupported_kind_has_a_label() {
        use omy_core::restore::UnsupportedKind as U;
        // 新增 UnsupportedKind 时 match 是穷尽的，编译器会拦住漏写；
        // 但「写了却写成 code() 那种英文代号」编译器管不了，所以这里
        // 额外确认每一项都不是代号原文——直接显示 "symlink" 给用户，
        // 和显示「未知原因」一样没用
        for k in [U::Mode, U::Btime, U::Owner, U::Xattr, U::Symlink] {
            let label = meta_item_label(k);
            assert_ne!(label, k.code(), "{:?} 的说明不能直接用英文代号", k);
            assert!(!label.is_empty(), "{:?} 缺中文说明", k);
        }
    }

    // sanitize_filename / safe_join 的测试跟着实现一起搬到了
    // omy_core::unpack——留在这里会变成「测一个自己不再拥有的行为」，
    // 而且两处断言迟早分歧
}
