//! 远程文件操作：浏览、上传、下载、跨位置复制。

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use clap::Args;
use omy_remote::RemoteStore;
use serde_json::json;
use tokio::io::AsyncRead;

use super::{
    Ctx, PlacePasswordArgs, connect_store, find_place, parent_name, place_needs_password,
    remote_id, resolve_place_password, resolve_place_password_if, rt,
};
use super::stores::AnyStore;
use crate::output::human_bytes;

/// 远程路径安全校验：拒绝 `..` 段。实现收在 `omy_remote::ops`，GUI/CLI 同一份。
fn ensure_safe_remote(path: &str) -> Result<()> {
    omy_remote::ensure_safe_remote(path).map_err(anyhow::Error::from)
}

/// 一次读取的分块大小。下载/跨位置复制按这个粒度边读边写，
/// 而不是把整文件读进内存——虽然本切片复制仍会聚合到目标后一次写出，
/// 但下载到本地是流式的。
const CHUNK: u64 = 1 << 20;

/// `omy remote ls <位置> [路径]`。
#[derive(Debug, Args)]
pub struct LsArgs {
    /// 位置 id（如 p1）或显示名
    pub place: String,
    /// 远程目录路径，默认根目录
    pub path: Option<String>,
    /// 位置密码通道（仅 per-place 加密的 Telegram 位置需要）
    #[command(flatten)]
    pub pw: PlacePasswordArgs,
}

/// `omy remote upload <位置> <本地路径> <远程目录>`。
#[derive(Debug, Args)]
pub struct UploadArgs {
    /// 位置 id（如 p1）或显示名
    pub place: String,
    /// 本地路径（文件则上传该文件；目录则递归上传整棵树）
    #[arg(value_name = "本地路径")]
    pub local: PathBuf,
    /// 远程目标目录（WebDAV 路径，如 / 或 /backup）
    #[arg(value_name = "远程目录")]
    pub remote_dir: String,
    /// 允许覆盖已存在的远程同名文件
    #[arg(long)]
    pub force: bool,
    /// 位置密码通道（仅 per-place 加密的 Telegram 位置需要）
    #[command(flatten)]
    pub pw: PlacePasswordArgs,
}

/// `omy remote download <位置> <远程文件> <本地路径>`。
#[derive(Debug, Args)]
pub struct DownloadArgs {
    /// 位置 id（如 p1）或显示名
    pub place: String,
    /// 远程文件：WebDAV 写路径（/backup/a.omy），Telegram 写 id（tg:<对话>:<消息>）
    #[arg(value_name = "远程文件")]
    pub remote: String,
    /// 本地保存路径
    #[arg(value_name = "本地路径")]
    pub local: PathBuf,
    /// 允许覆盖已存在的本地文件
    #[arg(long)]
    pub force: bool,
    /// 位置密码通道（仅 per-place 加密的 Telegram 位置需要）
    #[command(flatten)]
    pub pw: PlacePasswordArgs,
}

/// `omy remote copy <源位置>:<源文件> <目标位置>:<目标路径>`。
#[derive(Debug, Args)]
pub struct CopyArgs {
    /// 源位置与文件，形如 p1:/a.omy 或 p1:tg:<对话>:<消息>
    #[arg(value_name = "源位置:文件")]
    pub source: String,
    /// 目标位置与文件，形如 p2:/b.omy 或 p2:tg:<对话>/新名字
    #[arg(value_name = "目标位置:路径")]
    pub dest: String,
    /// 允许覆盖已存在的目标远程文件
    #[arg(long)]
    pub force: bool,
    /// 源位置密码：从环境变量读取（传变量名；仅源端是加密 Telegram 位置时需要）
    #[arg(long, value_name = "VAR")]
    pub source_password_env: Option<String>,
    /// 源位置密码：从文件读取首行
    #[arg(long, value_name = "PATH")]
    pub source_password_file: Option<PathBuf>,
    /// 源位置密码：从标准输入读取
    #[arg(long)]
    pub source_password_stdin: bool,
    /// 目标位置密码：从环境变量读取（传变量名；仅目标端是加密 Telegram 位置时需要）
    #[arg(long, value_name = "VAR")]
    pub dest_password_env: Option<String>,
    /// 目标位置密码：从文件读取首行
    #[arg(long, value_name = "PATH")]
    pub dest_password_file: Option<PathBuf>,
    /// 目标位置密码：从标准输入读取
    #[arg(long)]
    pub dest_password_stdin: bool,
}

/// `omy remote mkdir <位置> <远程目录>`。
#[derive(Debug, Args)]
pub struct MkdirArgs {
    /// 位置 id（如 p1）或显示名
    pub place: String,
    /// 远程目录路径（如 /backup/2026），缺失的中间层级会一并创建
    #[arg(value_name = "远程目录")]
    pub path: String,
    /// 位置密码通道（仅 per-place 加密的 Telegram 位置需要）
    #[command(flatten)]
    pub pw: PlacePasswordArgs,
}

/// `omy remote delete <位置> <远程路径>`。
#[derive(Debug, Args)]
pub struct DeleteArgs {
    /// 位置 id（如 p1）或显示名
    pub place: String,
    /// 远程文件或目录路径（目录会递归删除）
    #[arg(value_name = "远程路径")]
    pub path: String,
    /// 跳过确认（删除不可恢复）
    #[arg(long)]
    pub force: bool,
    /// 位置密码通道（仅 per-place 加密的 Telegram 位置需要）
    #[command(flatten)]
    pub pw: PlacePasswordArgs,
}

/// `omy remote move <位置> <源路径> <目标路径>`。
#[derive(Debug, Args)]
pub struct MoveArgs {
    /// 位置 id（如 p1）或显示名
    pub place: String,
    /// 源远程路径
    #[arg(value_name = "源路径")]
    pub source: String,
    /// 目标远程路径（与源同目录时即改名；跨目录暂不支持）
    #[arg(value_name = "目标路径")]
    pub dest: String,
    /// 允许覆盖已存在的同名文件
    #[arg(long)]
    pub force: bool,
    /// 位置密码通道（仅 per-place 加密的 Telegram 位置需要）
    #[command(flatten)]
    pub pw: PlacePasswordArgs,
}

/// `omy remote decrypt <位置> <远程.omy> <本地目录>`。
#[derive(Debug, Args)]
pub struct DecryptArgs {
    /// 位置 id（如 p1）或显示名
    pub place: String,
    /// 远程 .omy 文件路径
    #[arg(value_name = "远程.omy")]
    pub remote: String,
    /// 本地输出目录（不存在会创建）
    #[arg(value_name = "本地目录")]
    pub dest_dir: PathBuf,
    /// 允许覆盖本地已存在的明文文件
    #[arg(long)]
    pub force: bool,
    /// 从环境变量读取密码（传变量名）
    #[arg(long, value_name = "VAR")]
    pub password_env: Option<String>,
    /// 从文件读取密码
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// 从标准输入读取密码
    #[arg(long)]
    pub password_stdin: bool,
    /// 位置密码（解锁加密的 Telegram 位置 session）：从环境变量读取（传变量名）。
    /// 注意与上面的 `--password-*` 区分：那是 `.omy` 文件本身的密码。
    #[arg(long, value_name = "VAR")]
    pub place_password_env: Option<String>,
    /// 位置密码：从文件读取首行
    #[arg(long, value_name = "PATH")]
    pub place_password_file: Option<PathBuf>,
    /// 位置密码：从标准输入读取
    #[arg(long)]
    pub place_password_stdin: bool,
}

/// `omy remote ls`。
pub fn ls(ctx: &Ctx, a: &LsArgs) -> Result<()> {
    let sp = find_place(ctx.cfg, &a.place)?;
    let dir = a.path.as_deref().map(|p| remote_id(&sp.kind, p)).unwrap_or_default();
    ensure_safe_remote(&dir)?;

    let pw = resolve_place_password(&sp, &a.pw)?;
    let rt = rt()?;
    let store = rt
        .block_on(connect_store(&sp, pw.as_deref(), ctx.config_path))
        .with_context(|| format!("连接位置 {} 失败", sp.id))?;
    let entries = rt
        .block_on(store.list(&dir))
        .context("列目录失败")?;

    let rows: Vec<_> = entries
        .iter()
        .map(|e| {
            json!({
                "name": e.name,
                "id": e.id,
                "is_dir": e.is_dir,
                "size": e.size,
                "mtime": e.mtime,
            })
        })
        .collect();

    let human = entries
        .iter()
        .map(|e| {
            let kind = if e.is_dir { "d" } else { "-" };
            let size = e.size.map(human_bytes).unwrap_or_default();
            // 名字不能用来指代条目的位置要把 id 也列出来，不然下一条命令没法写
            let id = if sp.kind == "webdav" { String::new() } else { format!("{}  ", e.id) };
            format!("{kind} {size:>10}  {id}{}", e.name)
        })
        .collect::<Vec<_>>()
        .join("\n");
    ctx.out.result(&human, &json!({ "dir": if dir.is_empty() { "/" } else { &dir }, "entries": rows }));
    Ok(())
}

/// 拼接远程目录与名字（与 WebDAV 驱动 join 同语义）。
fn remote_join(parent: &str, name: &str) -> String {
    let p = parent.trim_end_matches('/');
    if p.is_empty() {
        format!("/{name}")
    } else {
        format!("{p}/{name}")
    }
}

/// 把 `--force` 换成上传时的策略，没给时先确认目标名字没被占用。
///
/// 上传本身只对路径型存储检查；Telegram 与飞书按「命令行默认不重名」的约定
/// 在这里问一次。
async fn refuse_unless<S: RemoteStore>(
    store: &S,
    dir: &str,
    name: &str,
    force: bool,
) -> Result<omy_remote::OnExisting> {
    if force {
        return Ok(omy_remote::OnExisting::Replace);
    }
    let how = omy_remote::OnExisting::Refuse;
    omy_remote::ensure_vacant(store, dir, name, how)
        .await
        .map_err(anyhow::Error::from)
        .context("支持覆盖的位置可加 --force 确认，飞书不支持覆盖")?;
    Ok(how)
}

/// 把单个本地文件提交到远程目录。
///
/// 走共享 [`omy_remote::commit_upload`]：能改名的位置先写临时名再 MOVE，
/// 失败精确清理；不支持改名的位置直写，失败尽力删、残留风险由 CommitError 带出。
async fn upload_one<S: RemoteStore>(
    store: &S,
    remote_dir: &str,
    local: &Path,
    name: &str,
    size: u64,
    force: bool,
) -> Result<()> {
    let existing = refuse_unless(store, remote_dir, name, force).await?;
    let caps = store.effective_capabilities(remote_dir).await?;
    let f = tokio::fs::File::open(local)
        .await
        .with_context(|| format!("打开本地文件 {} 失败", local.display()))?;
    let reader = Box::new(f) as Box<dyn AsyncRead + Unpin + Send>;
    omy_remote::commit_upload(store, caps, remote_dir, name, size, reader, None, existing)
        .await
        .map_err(anyhow::Error::from)?;
    Ok(())
}

/// 递归上传一个本地目录：先建远程镜像目录，再逐文件提交。
///
/// # 目录整体不是事务
///
/// 一个文件失败不会回滚已上传的兄弟文件——远程没有跨目录的事务语义。这里只
/// 逐项记录成功/失败，最后汇总，并明确告知「部分成功」，而不是假装整目录原子。
///
/// 返回的计数含所有子目录。只数自己这一层的话，子目录里有文件没传上去时命令
/// 照样显示成功、退出码 0；用它做备份再删本地文件，丢的就是那几个。
async fn upload_recursive<S: RemoteStore>(
    store: &S,
    remote_parent: &str,
    local_dir: &Path,
    force: bool,
) -> Result<serde_json::Value> {
    let name = local_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| String::from("upload"));
    let remote_root = remote_join(remote_parent, &name);
    omy_remote::ensure_remote_dir(store, &remote_root)
        .await
        .with_context(|| format!("创建远程目录 {remote_root} 失败"))?;

    let mut items = Vec::new();
    let mut n_ok = 0u64;
    let mut n_fail = 0u64;
    let mut n_bytes = 0u64;

    let mut rd = tokio::fs::read_dir(local_dir)
        .await
        .with_context(|| format!("读本地目录 {} 失败", local_dir.display()))?;
    while let Some(ent) = rd.next_entry().await? {
        let path = ent.path();
        let meta = ent.metadata().await?;
        if meta.is_dir() {
            match Box::pin(upload_recursive(store, &remote_root, &path, force)).await {
                Ok(sub) => {
                    let num = |k: &str| sub.get(k).and_then(serde_json::Value::as_u64).unwrap_or(0);
                    n_ok += num("files_ok");
                    n_fail += num("files_failed");
                    n_bytes += num("bytes");
                    items.push(sub);
                }
                // 这个子目录整个没传上去，其余的继续传。里面有多少文件不得而知，
                // 至少算一个失败，不能让整体显示成功
                Err(e) => {
                    n_fail += 1;
                    items.push(failed_item(&ent.file_name().to_string_lossy(), &e));
                }
            }
        } else if meta.is_file() {
            let fname = ent.file_name().to_string_lossy().into_owned();
            match upload_one(store, &remote_root, &path, &fname, meta.len(), force).await {
                Ok(()) => {
                    n_ok += 1;
                    n_bytes += meta.len();
                    items.push(json!({ "name": fname, "ok": true, "bytes": meta.len() }));
                }
                Err(e) => {
                    n_fail += 1;
                    items.push(failed_item(&fname, &e));
                }
            }
        }
    }

    Ok(json!({
        "dir": remote_root,
        "ok": n_fail == 0,
        "files_ok": n_ok,
        "files_failed": n_fail,
        "bytes": n_bytes,
        "items": items,
    }))
}

/// 报告里没传成的一项。
fn failed_item(name: &str, e: &anyhow::Error) -> serde_json::Value {
    let issue = e.chain().find_map(|cause| match cause.downcast_ref::<omy_remote::Error>() {
        Some(omy_remote::Error::FeishuPermission(issue)) => Some(issue.as_ref()),
        _ => None,
    });
    json!({ "name": name, "ok": false, "error": format!("{e:#}"), "permission_issue": issue })
}

/// 部分成功必须作为单个结构化错误返回，否则 --json 会输出报告和错误两份JSON。
#[derive(Debug)]
pub struct PartialUploadError { pub report: serde_json::Value, pub failed: u64 }
impl std::fmt::Display for PartialUploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f,"有 {} 个文件上传失败，已上传文件不回滚",self.failed) }
}
impl std::error::Error for PartialUploadError {}

/// `omy remote upload`：上传本地文件（或整个目录）到远程目录。
pub fn upload(ctx: &Ctx, a: &UploadArgs) -> Result<()> {
    let sp = find_place(ctx.cfg, &a.place)?;

    let meta = std::fs::metadata(&a.local)
        .with_context(|| format!("读取本地路径 {} 失败", a.local.display()))?;
    let dir = remote_id(&sp.kind, &a.remote_dir);
    ensure_safe_remote(&dir)?;
    let dir = if dir == "/" { String::new() } else { dir };

    let rt = rt()?;
    let pw = resolve_place_password(&sp, &a.pw)?;
    let store = rt
        .block_on(connect_store(&sp, pw.as_deref(), ctx.config_path))
        .with_context(|| format!("连接位置 {} 失败", sp.id))?;
    let caps = rt.block_on(store.effective_capabilities(&dir))?;
    omy_remote::require_capability("write", caps.write)
        .map_err(anyhow::Error::from)?;

    if meta.is_dir() {
        let report = rt.block_on(upload_recursive(&store, &dir, &a.local, a.force))?;
        let num = |k: &str| report.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
        let failed = num("files_failed");
        let ok = num("files_ok");
        let bytes = num("bytes");
        if failed > 0 {
            ctx.out.warn(&format!(
                "目录上传非事务：成功 {ok} 个、失败 {failed} 个（共 {}），已上传的不会回滚",
                human_bytes(bytes)
            ));
        } else {
            ctx.out.result(
                &format!("已上传目录 {} → {}（{ok} 个文件，{}）", a.local.display(), dir, human_bytes(bytes)),
                &report,
            );
        }
        if failed > 0 {
            return Err(PartialUploadError { report, failed }.into());
        }
        return Ok(());
    }

    let size = meta.len();
    let name = a
        .local
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| String::from("upload.bin"));
    rt.block_on(upload_one(&store, &dir, &a.local, &name, size, a.force))?;

    ctx.out.result(
        &format!("已上传 {} → {}/{name}", a.local.display(), if dir.is_empty() { "/" } else { &dir }),
        &json!({ "remote": remote_join(&dir, &name), "size": size }),
    );
    Ok(())
}

/// 按远程路径解析出条目（拿大小）。
///
/// 必须先知道总大小：WebDAV 的 `read_range` 在 offset 越过文件尾时返回
/// `416 Range Not Satisfiable` 错误，而不是空响应。若靠「读到空就停」循环，
/// 最后一次必然发越界 Range 而崩——这正是端到端测试抓到的真缺陷。
pub(super) async fn entry_by_path(store: &AnyStore, path: &str) -> Result<omy_remote::Entry> {
    if let Some(entry) = store.stat(path).await? { return Ok(entry); }
    let (parent, name) = parent_name(path);
    let entries = store
        .list(&parent)
        .await
        .with_context(|| format!("列目录 {parent:?} 失败"))?;
    entries
        .into_iter()
        .find(|e| e.id == path || (!e.is_dir && !name.is_empty() && e.name == name))
        .ok_or_else(|| anyhow!("远程文件 {path} 不存在"))
}

/// `omy remote download`：分块流式写本地。
pub fn download(ctx: &Ctx, a: &DownloadArgs) -> Result<()> {
    let sp = find_place(ctx.cfg, &a.place)?;
    let id = remote_id(&sp.kind, &a.remote);
    ensure_safe_remote(&id)?;

    // 覆盖守卫：本地文件已存在时必须显式 --force，避免静默覆盖本地文件。
    if a.local.exists() && !a.force {
        bail!("本地已存在 {}；确认覆盖请加 --force", a.local.display());
    }

    let rt = rt()?;
    let pw = resolve_place_password(&sp, &a.pw)?;
    let store = rt
        .block_on(connect_store(&sp, pw.as_deref(), ctx.config_path))
        .with_context(|| format!("连接位置 {} 失败", sp.id))?;
    let total = rt
        .block_on(entry_by_path(&store, &id))?
        .size
        .ok_or_else(|| anyhow!("远程文件 {id} 大小未知"))?;

    // 先写临时文件，收全了才换过去：`--force` 时中途断线，原来的文件还在
    let mut out = omy_core::fsatomic::AtomicWriter::create(&a.local)
        .with_context(|| format!("创建本地文件 {} 失败", a.local.display()))?;
    let mut written = 0u64;
    while written < total {
        let want = CHUNK.min(total - written);
        let buf = rt
            .block_on(store.read_range(&id, written, want))
            .context("读取远程文件失败")?;
        if buf.is_empty() {
            break;
        }
        out.write_all(&buf)
            .with_context(|| format!("写入本地文件 {} 失败", a.local.display()))?;
        written = written.saturating_add(buf.len() as u64);
    }
    if written != total {
        bail!("远程文件 {id} 下载不完整：{written}/{total} 字节");
    }
    out.commit().with_context(|| format!("写入本地文件 {} 失败", a.local.display()))?;
    ctx.out.result(
        &format!("已下载 {} → {}（{}）", id, a.local.display(), human_bytes(written)),
        &json!({ "remote": id, "local": a.local, "bytes": written }),
    );
    Ok(())
}

/// 解析 `位置:路径` 形式的参数。
fn split_place_path(s: &str, what: &str) -> Result<(String, String)> {
    let (place, path) = s
        .split_once(':')
        .ok_or_else(|| anyhow!("{what} 必须是「位置:远程路径」形式，如 p1:/a.omy（收到 {s:?}）"))?;
    Ok((place.to_string(), path.to_string()))
}

/// `omy remote copy`：跨位置复制。
///
/// 两个位置都是 WebDAV，「原样字节搬运」不涉及解密，复制的就是密文
/// （或普通文件字节），两端无需共享密码。
///
/// 传输是**有界流式**的：用一个带背压的管道（`tokio::io::duplex`）把源端分块
/// `read_range` 喂给目标端 `write_stream`，内存里同时只有一两块，不再把整文件
/// 聚合进 Vec——大文件不会 OOM。
pub fn copy(ctx: &Ctx, a: &CopyArgs) -> Result<()> {
    let (src_place, src_path) = split_place_path(&a.source, "源")?;
    let (dst_place, dst_path) = split_place_path(&a.dest, "目标")?;

    let src_sp = find_place(ctx.cfg, &src_place)?;
    let dst_sp = find_place(ctx.cfg, &dst_place)?;

    // 把平铺的 --source-password-* / --dest-password-* 收进两个独立通道。
    let src_pw_args = PlacePasswordArgs {
        password_env: a.source_password_env.clone(),
        password_file: a.source_password_file.clone(),
        password_stdin: a.source_password_stdin,
    };
    let dst_pw_args = PlacePasswordArgs {
        password_env: a.dest_password_env.clone(),
        password_file: a.dest_password_file.clone(),
        password_stdin: a.dest_password_stdin,
    };

    // 先探两端「到底要不要密码」。不需要的那端即使标了 stdin 也不读，避免误吞 stdin。
    let src_need = place_needs_password(&src_sp)?;
    let dst_need = place_needs_password(&dst_sp)?;
    // 双 stdin 冲突：只有两端都真的需要密码、且都选 stdin 才拒绝——
    // 一条 stdin 流只能读一次；只有一端需要时另一端的 stdin 标志无害（根本不读）。
    if src_need && dst_need && a.source_password_stdin && a.dest_password_stdin {
        bail!(
            "源与目标都需要位置密码，且都指定了 --source-password-stdin/--dest-password-stdin：\
             一条 stdin 只能读一次。请把其中一端改用 --source-password-file/--source-password-env\
             或 --dest-password-file/--dest-password-env"
        );
    }
    let src_pw = resolve_place_password_if(&src_sp, &src_pw_args, src_need)?;
    let dst_pw = resolve_place_password_if(&dst_sp, &dst_pw_args, dst_need)?;

    let rt = rt()?;
    let src = rt
        .block_on(connect_store(&src_sp, src_pw.as_deref(), ctx.config_path))
        .with_context(|| format!("连接源位置 {} 失败", src_sp.id))?;
    let dst = rt
        .block_on(connect_store(&dst_sp, dst_pw.as_deref(), ctx.config_path))
        .with_context(|| format!("连接目标位置 {} 失败", dst_sp.id))?;
    if !dst.capabilities().any_write() {
        bail!("目标位置 {} 是只读的，不能复制过去", dst_sp.id);
    }

    let src_id = remote_id(&src_sp.kind, &src_path);
    ensure_safe_remote(&src_id)?;
    let dst_id = remote_id(&dst_sp.kind, &dst_path);
    ensure_safe_remote(&dst_id)?;
    let (dst_dir, mut dst_name) = parent_name(&dst_id);

    // 按已知大小分块，避免读越界 Range 触发 416。
    let source = rt.block_on(entry_by_path(&src, &src_id))?;
    let total = source.size.ok_or_else(|| anyhow!("源文件 {src_id} 大小未知"))?;
    // 目标只写了对话，没说叫什么：沿用源文件的名字
    if dst_name.is_empty() {
        dst_name = source.name;
    }

    // 覆盖守卫：目标已存在同名文件时必须显式 --force。
    let existing = rt.block_on(refuse_unless(&dst, &dst_dir, &dst_name, a.force))?;

    // 目标目录级有效能力：决定走临时名+rename 还是直写。
    let dst_caps = rt
        .block_on(dst.effective_capabilities(&dst_dir))
        .context("查询目标位置能力失败")?;

    let entry = rt.block_on(copy_stream(
        &src, &dst, &src_id, &dst_dir, &dst_name, total, dst_caps, existing,
    ))?;

    ctx.out.result(
        &format!("已复制 {} → {}（{}）", src_id, entry.id, human_bytes(total)),
        &json!({ "from": src_id, "to": entry.id, "bytes": total }),
    );
    Ok(())
}

/// 下载错误也要等待上传侧完成失败清理，不能丢掉任务句柄再销毁 runtime。
#[allow(clippy::too_many_arguments)]
async fn copy_stream<S: RemoteStore, T: RemoteStore>(
    src: &S,
    dst: &T,
    src_id: &str,
    dst_dir: &str,
    dst_name: &str,
    total: u64,
    dst_caps: omy_remote::Capabilities,
    existing: omy_remote::OnExisting,
) -> Result<omy_remote::Entry> {
    let (pipe_read, mut pipe_write) = tokio::io::duplex(64 * 1024);
    let upload = omy_remote::commit_upload(
        dst,
        dst_caps,
        dst_dir,
        dst_name,
        total,
        Box::new(pipe_read),
        None,
        existing,
    );
    let produce = async move {
        let mut off = 0u64;
        while off < total {
            let want = CHUNK.min(total - off);
            let buf = src.read_range(src_id, off, want).await?;
            if buf.is_empty() || buf.len() as u64 > want {
                bail!("源文件 {src_id} 读取不完整：{off}/{total} 字节");
            }
            tokio::io::AsyncWriteExt::write_all(&mut pipe_write, &buf).await?;
            off += buf.len() as u64;
        }
        Ok::<(), anyhow::Error>(())
    };
    // produce 的所有退出路径都会 drop 写端，upload 看到 EOF 后完成清理再返回。
    let (committed, produced) = tokio::join!(upload, produce);
    let entry = committed.map_err(anyhow::Error::from)?;
    if let Err(error) = produced {
        let cleaned = omy_remote::cleanup_remote(dst, dst_caps, Some(&entry.id)).await;
        if !cleaned {
            bail!("{error}（服务端可能残留未清理的半成品对象，请手动检查）");
        }
        return Err(error);
    }
    Ok(entry)
}

/// 连到位置并取该目录的「有效能力」。
///
/// 必须按目录级有效能力做门禁，而不是位置级上界：只读对话、不可写的目录
/// 必须在这里就被拦住，而不是把请求发出去再被服务端拒。
fn connect_with_caps(
    ctx: &Ctx,
    place: &str,
    dir: &str,
    pw: Option<&[u8]>,
) -> Result<(tokio::runtime::Runtime, AnyStore, omy_remote::Capabilities)> {
    let sp = find_place(ctx.cfg, place)?;
    let rt = rt()?;
    let store = rt
        .block_on(connect_store(&sp, pw, ctx.config_path))
        .with_context(|| format!("连接位置 {} 失败", sp.id))?;
    let caps = rt
        .block_on(store.effective_capabilities(dir))
        .context("查询位置能力失败")?;
    Ok((rt, store, caps))
}

/// `omy remote mkdir`：递归建远程目录（缺失的中间层级一并创建）。
pub fn mkdir(ctx: &Ctx, a: &MkdirArgs) -> Result<()> {
    let sp = find_place(ctx.cfg, &a.place)?;
    let path = remote_id(&sp.kind, &a.path);
    ensure_safe_remote(&path)?;
    let pw = resolve_place_password(&sp, &a.pw)?;
    // 待创建目录尚不存在，不能先解析它查询权限；各级创建仍由驱动按真实父目录校验。
    let (rt, store, caps) = connect_with_caps(ctx, &a.place, "", pw.as_deref())?;
    omy_remote::require_capability("create_dir", caps.create_dir)
        .map_err(anyhow::Error::from)?;

    rt.block_on(omy_remote::ensure_remote_dir(&store, &path))
        .map_err(|e| anyhow!("建远程目录失败: {e}"))?;

    ctx.out.result(
        &format!("已创建远程目录 {path}"),
        &json!({ "path": path }),
    );
    Ok(())
}

/// `omy remote delete`：删除远程文件或目录（目录递归删除，不可恢复）。
pub fn delete(ctx: &Ctx, a: &DeleteArgs) -> Result<()> {
    let sp = find_place(ctx.cfg, &a.place)?;
    let path = remote_id(&sp.kind, &a.path);
    ensure_safe_remote(&path)?;
    let (parent, _name) = parent_name(&path);

    let pw = resolve_place_password(&sp, &a.pw)?;
    let (rt, store, caps) = connect_with_caps(ctx, &a.place, &parent, pw.as_deref())?;
    omy_remote::require_capability("delete", caps.delete)
        .map_err(anyhow::Error::from)?;

    // 先解析出条目 id（delete 按 id 操作），不存在直接报错而不是默默「成功」。
    let entry = rt.block_on(entry_by_path(&store, &path))?;

    if !a.force && !ctx.out.confirm(
        format!("将永久删除远程 {}（不可恢复）。继续？[y/N] ", path).as_str(),
        ctx.assume_yes,
    ) {
        bail!("已取消");
    }

    rt.block_on(store.delete(&entry.id))
        .map_err(|e| anyhow!("删除失败: {e}"))?;

    ctx.out.result(
        &format!("已删除远程 {path}"),
        &json!({ "deleted": path }),
    );
    Ok(())
}

/// `omy remote move`：把远程条目改名（同目录内移动）。
///
/// 叫 move 而不是 rename，是为了和 `remote rename <位置> <新名字>`（改的是
/// 本地显示名）区分开。跨目录移动受限于当前 store 抽象只暴露同目录 rename，
/// 暂不支持，会明确报错。
pub fn r#move(ctx: &Ctx, a: &MoveArgs) -> Result<()> {
    let sp = find_place(ctx.cfg, &a.place)?;
    let src = remote_id(&sp.kind, &a.source);
    ensure_safe_remote(&src)?;
    let dst = remote_id(&sp.kind, &a.dest);
    ensure_safe_remote(&dst)?;
    let (src_parent, src_name) = parent_name(&src);
    let (dst_parent, dst_name) = parent_name(&dst);

    if src_parent != dst_parent {
        bail!("跨目录移动暂不支持：源 {src:?} 与目标 {dst:?} 不在同一目录");
    }
    if src_name == dst_name {
        bail!("源与目标同名，无需移动");
    }

    let pw = resolve_place_password(&sp, &a.pw)?;
    let (rt, store, caps) =
        connect_with_caps(ctx, &a.place, &src_parent, pw.as_deref())?;
    omy_remote::require_capability("rename", caps.rename)
        .map_err(anyhow::Error::from)?;

    let entry = rt.block_on(entry_by_path(&store, &src))?;
    let existing = rt.block_on(refuse_unless(&store, &dst_parent, &dst_name, a.force))?;
    rt.block_on(store.rename(&entry.id, &dst_name, existing))
        .map_err(|e| anyhow!("移动失败: {e}"))?;

    ctx.out.result(
        &format!("已移动 {} → {}", src, dst),
        &json!({ "from": src, "to": dst }),
    );
    Ok(())
}

/// `omy remote decrypt`：远程单文件 .omy 直接流式解密到本地目录。
///
/// 不先把整份密文下载到磁盘——只取头部，再按块边下边解边写，与 GUI
/// `remote_decrypt_to_local` 走同一份 `omy_remote::decrypt_stream_to_local`：
/// `.part` 临时写、改名前二次查存在性、失败清理都在共享层里。
pub fn decrypt(ctx: &Ctx, a: &DecryptArgs) -> Result<()> {
    let sp = find_place(ctx.cfg, &a.place)?;
    let id = remote_id(&sp.kind, &a.remote);
    ensure_safe_remote(&id)?;
    std::fs::create_dir_all(&a.dest_dir)
        .with_context(|| format!("创建本地目录 {} 失败", a.dest_dir.display()))?;

    // 位置密码（解锁加密 Telegram session）与 .omy 文件密码是两码事。
    let place_pw_args = PlacePasswordArgs {
        password_env: a.place_password_env.clone(),
        password_file: a.place_password_file.clone(),
        password_stdin: a.place_password_stdin,
    };
    let pw = resolve_place_password(&sp, &place_pw_args)?;
    let rt = rt()?;
    let store = rt
        .block_on(connect_store(&sp, pw.as_deref(), ctx.config_path))
        .with_context(|| format!("连接位置 {} 失败", sp.id))?;

    let entry = rt.block_on(entry_by_path(&store, &id))?;
    if entry.is_dir {
        bail!("远程 {id} 是目录；`remote decrypt` 只解单文件");
    }
    let size = entry
        .size
        .ok_or_else(|| anyhow!("远程文件 {id} 大小未知"))?;

    // 只读头部（按 header_len 补读），不下载整份密文。CLI 不配置密文块缓存，
    // 传 None：只跑一次的解密没必要落一份密文在本地。
    let header = rt
        .block_on(omy_remote::fetch_header(&store, &entry.id, size, None, &sp.id))
        .map_err(|e| anyhow!("读取远程文件头失败: {e}"))?;
    let parsed = omy_core::file::peek_header(&header)
        .map_err(|_| anyhow!("远程文件 {id} 不是有效的 .omy"))?;

    // 密码走安全通道：--password-stdin/file/env 或交互式不回显，绝不进命令行参数。
    let src = crate::password::PasswordSource {
        env: a.password_env.clone(),
        file: a.password_file.clone(),
        stdin: a.password_stdin,
    };
    let pw = crate::password::read_password(&src, "解锁该文件的密码", false)?;
    let kek = omy_core::crypto::Kek::from_password(&pw, &parsed.vault_salt, parsed.argon2_params())
        .map_err(|e| anyhow!("派生密钥失败: {e}"))?;
    // 先 open 一次做能力判定与取名/大小；真正解密在共享层里再 open 一次。
    let probe = omy_core::file::open(&header, std::slice::from_ref(&kek))
        .map_err(|_| anyhow!("密码错误或文件损坏"))?;
    if probe.is_container() {
        bail!("远程 {id} 是加密文件夹（容器），`remote decrypt` 本期只解单文件");
    }
    let raw_name = probe
        .filename()
        .map_err(|_| anyhow!("文件头部缺少文件名"))?;
    // 文件名来自加密文件内部 TLV，是不可信输入，必须清洗防路径穿越。
    let safe = omy_core::unpack::sanitize_filename(&raw_name);
    let plaintext_size = probe.header.plaintext_size;

    let outcome = rt
        .block_on(omy_remote::decrypt_stream_to_local(
            omy_remote::DecryptStreamRequest {
                store: std::sync::Arc::new(store),
                place_id: sp.id.clone(),
                id: entry.id.clone(),
                total_ct_size: size,
                header,
                keks: vec![kek],
                cache: None,
                dest_dir: a.dest_dir.clone(),
                safe_name: safe.clone(),
                plaintext_size,
                force: a.force,
                rt: rt.handle().clone(),
            },
        ))
        .map_err(|e| anyhow!("解密到本地失败: {e}"))?;

    ctx.out.result(
        &format!(
            "已解密 {} → {}（{}）",
            id,
            outcome.saved_path.display(),
            human_bytes(outcome.bytes)
        ),
        &json!({
            "remote": id,
            "saved": outcome.saved_path,
            "name": outcome.name,
            "bytes": outcome.bytes,
        }),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::remote::abs;

    struct CopyStore {
        bytes: Vec<u8>,
        fail_read: bool,
        fail_write: bool,
        objects: std::sync::Mutex<Vec<String>>,
        deleted: std::sync::Mutex<Vec<String>>,
    }

    impl CopyStore {
        fn new(bytes: Vec<u8>) -> Self {
            Self {
                bytes,
                fail_read: false,
                fail_write: false,
                objects: std::sync::Mutex::new(Vec::new()),
                deleted: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl RemoteStore for CopyStore {
        fn capabilities(&self) -> omy_remote::Capabilities {
            omy_remote::Capabilities::cloud_writable()
        }
        fn describe(&self) -> String {
            "copy-test".into()
        }
        async fn list(&self, _: &str) -> omy_remote::Result<Vec<omy_remote::Entry>> {
            Ok(Vec::new())
        }
        async fn read_range(&self, _: &str, offset: u64, len: u64) -> omy_remote::Result<Vec<u8>> {
            if self.fail_read && offset > 0 {
                return Err(omy_remote::Error::Network("断线".into()));
            }
            Ok(self
                .bytes
                .get(offset as usize..(offset + len) as usize)
                .unwrap_or_default()
                .to_vec())
        }
        fn child_id(&self, dir: &str, name: &str) -> Option<String> {
            Some(format!("{dir}/{name}"))
        }
        async fn create_dir(&self, dir: &str, name: &str) -> omy_remote::Result<omy_remote::Entry> {
            Ok(omy_remote::Entry {
                id: format!("{dir}/{name}"),
                name: name.to_owned(),
                is_dir: true,
                size: None,
                mtime: None,
                etag: None,
                thumb: None,
                media_tab: None,
            })
        }
        async fn write_stream(
            &self,
            dir: &str,
            name: &str,
            size: u64,
            mut reader: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        ) -> omy_remote::Result<omy_remote::Entry> {
            self.objects.lock().unwrap().push(format!("{dir}/{name}"));
            if self.fail_write {
                return Err(omy_remote::Error::Network("上传失败".into()));
            }
            let mut bytes = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut bytes).await?;
            if bytes.len() as u64 != size {
                return Err(omy_remote::Error::Protocol("源流取消".into()));
            }
            Ok(omy_remote::Entry {
                id: format!("{dir}/{name}"),
                name: name.into(),
                is_dir: false,
                size: Some(size),
                mtime: None,
                etag: None,
                thumb: None,
                media_tab: None,
            })
        }
        async fn rename(
            &self,
            id: &str,
            name: &str,
            _: omy_remote::OnExisting,
        ) -> omy_remote::Result<()> {
            let mut objects = self.objects.lock().unwrap();
            objects.retain(|s| s != id);
            objects.push(format!("/target/{name}"));
            Ok(())
        }
        async fn delete(&self, id: &str) -> omy_remote::Result<()> {
            // 必须跨一次 await，才能抓到“返回错误就抛弃清理任务”的回归。
            tokio::task::yield_now().await;
            self.deleted.lock().unwrap().push(id.into());
            self.objects.lock().unwrap().retain(|s| s != id);
            Ok(())
        }
    }

    /// 不这样会怎样：下载断线后 runtime 提前销毁，临时对象清理 future 来不及执行。
    #[tokio::test]
    async fn copy_read_failure_waits_for_cleanup_and_keeps_source() {
        let bytes: Vec<u8> = (0..CHUNK + 1).map(|i| (i % 251) as u8).collect();
        let mut src = CopyStore::new(bytes.clone());
        src.fail_read = true;
        let dst = CopyStore::new(Vec::new());
        assert!(
            copy_stream(
                &src,
                &dst,
                "/source",
                "/target",
                "final",
                bytes.len() as u64,
                dst.capabilities(),
                omy_remote::OnExisting::Refuse,
            )
            .await
            .is_err(),
            "断线不能报告成功"
        );
        assert!(
            dst.objects.lock().unwrap().is_empty(),
            "返回失败前必须删掉半成品"
        );
        assert_eq!(
            dst.deleted.lock().unwrap().len(),
            1,
            "即使读侧先失败，也必须等待上传侧清理"
        );
        assert_eq!(src.bytes, bytes, "复制失败必须保留源数据");
    }

    /// 不这样会怎样：目标提前失败后读侧永远卡在满管道，CLI 不能退出。
    #[tokio::test]
    async fn copy_write_failure_closes_pipe_and_cleans_up() {
        let src = CopyStore::new((0..CHUNK + 1).map(|i| (i % 251) as u8).collect());
        let mut dst = CopyStore::new(Vec::new());
        dst.fail_write = true;
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            copy_stream(
                &src,
                &dst,
                "/source",
                "/target",
                "final",
                src.bytes.len() as u64,
                dst.capabilities(),
                omy_remote::OnExisting::Refuse,
            ),
        )
        .await;
        assert!(
            outcome.expect("失败时不能挂起").is_err(),
            "上传失败必须返回错误"
        );
        assert!(
            dst.objects.lock().unwrap().is_empty(),
            "失败后临时对象必须清理"
        );
    }

    /// 不这样会怎样：等待双方退出的编排改动可能把正常复制也判成取消。
    #[tokio::test]
    async fn copy_success_commits_final_identity() {
        let src = CopyStore::new(b"abc".to_vec());
        let dst = CopyStore::new(Vec::new());
        let entry = copy_stream(
            &src,
            &dst,
            "/source",
            "/target",
            "final",
            3,
            dst.capabilities(),
            omy_remote::OnExisting::Refuse,
        )
        .await
        .expect("正常复制");
        assert_eq!(entry.id, "/target/final", "返回身份必须是已提交对象");
        assert_eq!(
            *dst.objects.lock().unwrap(),
            vec!["/target/final"],
            "成功只留下最终对象"
        );
        assert_eq!(src.bytes, b"abc", "复制成功仍保留源数据");
    }

    /// 不这样会怎样：零长度文件被拒绝或等待一个永远不会产生的源分块。
    #[tokio::test]
    async fn empty_copy_commits_an_empty_object() {
        let src = CopyStore::new(Vec::new());
        let dst = CopyStore::new(Vec::new());
        let entry = copy_stream(&src,&dst,"/empty","/target","empty",0,dst.capabilities(),omy_remote::OnExisting::Refuse).await.expect("空文件复制");
        assert_eq!(entry.size,Some(0),"不能把空文件当未知长度");
        assert_eq!(entry.id,"/target/empty","空文件同样要提交最终身份");
    }

    /// 远程路径必须统一成绝对路径，且父子拆分正确。
    ///
    /// 不这样会怎样：用户写相对路径时拼出 /foo//bar 或漏了前导 /，
    /// WebDAV 服务端要么 404 要么落到意外目录，而命令「成功」。
    #[test]
    fn path_normalization_and_split() {
        assert_eq!(abs("foo/bar.txt"), "/foo/bar.txt");
        assert_eq!(abs("/foo/bar.txt"), "/foo/bar.txt");
        assert_eq!(parent_name("/a/b/c.txt"), ("/a/b".to_string(), "c.txt".to_string()));
        assert_eq!(parent_name("/top.txt"), (String::new(), "top.txt".to_string()));
        assert_eq!(parent_name(&abs("rel.txt")), (String::new(), "rel.txt".to_string()));
    }

    /// Telegram 用 id 指代条目，不能当路径改写；别的位置照旧按路径处理。
    ///
    /// 不这样会怎样：`tg:1:2` 前面被加上斜杠，之后必然报「不是 Telegram 的目录
    /// id」，下载、上传、删除没有一个能用。
    #[test]
    fn telegram_ids_are_not_rewritten_as_paths() {
        let tg = "telegram";
        assert_eq!(remote_id(tg, " tg:-1001:42 "), "tg:-1001:42");
        assert_eq!(remote_id(tg, "/"), "", "根目录是对话列表");
        let split = |s: &str| parent_name(&remote_id(tg, s));
        assert_eq!(split("tg:-1001:42"), ("tg:-1001".into(), String::new()));
        assert_eq!(split("tg:-1001/新名字.mp4"), ("tg:-1001".into(), "新名字.mp4".into()));
        assert_eq!(split("tg:-1001"), ("tg:-1001".into(), String::new()));
        // WebDAV 上真有叫这个名字的文件时，它就是一个普通路径
        assert_eq!(remote_id("webdav", "tg:1:2"), "/tg:1:2");
        assert_eq!(remote_id("feishu", "fs:file:x"), "/fs:file:x");
    }

    /// `位置:路径` 必须有冒号，否则报错。
    #[test]
    fn split_requires_colon() {
        assert!(split_place_path("p1:/a.omy", "源").is_ok());
        assert!(split_place_path("no-colon", "源").is_err());
    }

    /// 远程路径里的 `..` 段必须被拒，正常路径放行。
    ///
    /// 不这样会怎样：`/backup/../etc` 这类路径若被服务端规范化，就越级写到了
    /// 预料之外的目录，而命令照常「成功」。客户端必须在发请求前挡住。
    #[test]
    fn dotdot_path_is_rejected() {
        assert!(ensure_safe_remote("/backup/a.omy").is_ok());
        assert!(ensure_safe_remote("/a/b/c.txt").is_ok());
        assert!(ensure_safe_remote("/backup/../etc/passwd").is_err());
        assert!(ensure_safe_remote("/../etc").is_err());
        assert!(ensure_safe_remote("/a/../b").is_err());
    }

    /// 不这样会怎样：深层文件没传上去，命令却显示成功、退出码 0。
    #[tokio::test]
    async fn a_failure_deep_inside_counts_for_the_whole_upload() {
        let root = std::env::temp_dir().join(format!("omy-up-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a").join("b")).unwrap();
        std::fs::write(root.join("a").join("b").join("deep.txt"), b"x").unwrap();
        let mut store = CopyStore::new(Vec::new());
        store.fail_write = true;
        let report = upload_recursive(&store, "", &root, false).await.unwrap();
        assert_eq!(report["files_failed"], 1);
        assert_eq!(report["ok"], false);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
