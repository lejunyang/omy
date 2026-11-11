//! 文件密钥 CLI 外壳。保存、备份和导入均由 omy-secret 与 GUI 共用。

use super::Ctx;
use anyhow::{Context as _, Result, bail};
use clap::{Args, Subcommand};
use omy_core::asymmetric::{PrivateKey, PublicKey};
use omy_core::crypto::Kek;
use omy_secret::file_keys::{KeyBook, protector};
use crate::password::{PasswordSource, read_password};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// 列出保存的公钥／私钥，不输出任何私钥内容
    List,
    /// 生成并加密保存一对文件密钥
    Generate(NameArgs),
    /// 保存可公开分享的公钥
    ImportPublic(PublicArgs),
    /// 导入密码加密的私钥备份
    ImportPrivate(BackupArgs),
    /// 导出密码加密私钥备份，不输出私钥明文
    ExportPrivate(BackupArgs),
    /// 仅移除本机记录，不修改任何文件的公钥访问
    Remove(IdArgs),
}

#[derive(Debug, Args)]
pub struct NameArgs { pub name: String }
#[derive(Debug, Args)]
pub struct IdArgs { pub id: String }
#[derive(Debug, Args)]
pub struct PublicArgs {
    pub name: String,
    /// 公钥文本；公开信息，可直接放命令行
    #[arg(long, conflicts_with = "file")]
    pub public_key: Option<String>,
    /// 公钥文本文件
    #[arg(long)]
    pub file: Option<PathBuf>,
}
#[derive(Debug, Args)]
pub struct BackupArgs {
    /// 导出时为密钥指纹，导入时为新条目的显示名
    pub key: String,
    pub path: PathBuf,
    /// 私钥备份密码的环境变量名，不是密码本身
    #[arg(long)]
    pub password_env: Option<String>,
    #[arg(long)]
    pub password_file: Option<PathBuf>,
    #[arg(long)]
    pub password_stdin: bool,
}

pub fn book(ctx: &Ctx<'_>) -> Result<KeyBook> {
    match ctx.config_path {
        Some(path) => Ok(KeyBook::at(path.to_path_buf())),
        None => Ok(KeyBook::default_location()?),
    }
}

pub fn run(ctx: &Ctx<'_>, cmd: &Cmd) -> Result<()> {
    let book = book(ctx)?;
    match cmd {
        Cmd::List => {
            let keys = book.list()?;
            ctx.out.result("", &serde_json::json!({ "keys": keys }));
            for key in keys {
                ctx.out.info(&format!("{}  {}  {}\n{}", key.id, key.name, if key.has_private_key { "公钥／私钥" } else { "仅公钥" }, key.public_key));
            }
        }
        Cmd::Generate(a) => {
            let p = protector()?;
            let key = book.generate(&a.name, &*p)?;
            ctx.out.result("", &serde_json::json!({ "key": key }));
            ctx.out.success(&format!("已加密保存密钥对 {}\n{}\n请用 key pair export-private 导出跨设备备份。", key.id, key.public_key));
        }
        Cmd::ImportPublic(a) => {
            let text = match (&a.public_key, &a.file) {
                (Some(text), None) => text.clone(),
                (None, Some(path)) => read_public_text(path)?,
                _ => bail!("请指定 --public-key 或 --file"),
            };
            let key = book.import_public(&a.name, &text)?;
            ctx.out.result("", &serde_json::json!({ "key": key }));
            ctx.out.success("公钥已保存");
        }
        Cmd::ImportPrivate(a) | Cmd::ExportPrivate(a) => {
            let p = protector()?;
            let source = PasswordSource { env: a.password_env.clone(), file: a.password_file.clone(), stdin: a.password_stdin };
            let password = Zeroizing::new(read_password(&source, "私钥备份密码", matches!(cmd, Cmd::ExportPrivate(_)) && source.is_interactive())?);
            if matches!(cmd, Cmd::ImportPrivate(_)) {
                let key = book.import_private(&a.key, &a.path, &password, &*p)?;
                ctx.out.result("", &serde_json::json!({ "key": key }));
                ctx.out.success("私钥备份已导入并加密保存在本机");
            } else {
                book.export_private(&a.key, &a.path, &password, &*p)?;
                ctx.out.result("", &serde_json::json!({ "output": a.path }));
                ctx.out.success("密码加密的私钥备份已导出");
            }
        }
        Cmd::Remove(a) => {
            book.remove(&a.id)?;
            ctx.out.success("本机密钥已移除；既有加密文件访问未改变");
        }
    }
    Ok(())
}

fn read_public_text(path: &Path) -> Result<String> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    std::fs::File::open(path).with_context(|| format!("打开公钥文件 {} 失败", path.display()))?.take(257).read_to_end(&mut bytes)?;
    if bytes.len() > 256 { bail!("公钥文件过长，请使用单个公钥文本文件"); }
    Ok(String::from_utf8(bytes)?.trim().to_owned())
}

/// 支持已保存条目标识或公开文本，不要求加密端保存对应私钥。
pub fn public_keys(ctx: &Ctx<'_>, values: &[String], files: &[PathBuf]) -> Result<Vec<PublicKey>> {
    let mut keys = Vec::new();
    for value in values {
        keys.push(if value.starts_with("omy-public-v1:") { PublicKey::from_text(value)? } else { book(ctx)?.public_key(value)? });
    }
    for path in files { keys.push(PublicKey::from_text(&read_public_text(path)?)?); }
    omy_core::asymmetric::validate_public_keys(&keys)?;
    Ok(keys)
}

/// 仅在 Rust 内从保存条目解出私钥，不能经命令输出或参数传递私钥正文。
pub fn private_keys(ctx: &Ctx<'_>, ids: &[String]) -> Result<Vec<PrivateKey>> {
    if ids.is_empty() { return Ok(Vec::new()); }
    let p = protector()?;
    let book = book(ctx)?;
    ids.iter().map(|id| book.unlock(id, &*p).map_err(Into::into)).collect()
}

#[derive(Debug, Args)]
pub struct AccessArgs {
    /// 单文件、目录包或加密树
    pub path: PathBuf,
    /// 不修改，只读取当前允许访问的公钥
    #[arg(long, conflicts_with_all = ["public_key", "public_key_file", "clear"])]
    pub list: bool,
    /// 替换为这些公钥：公开文本或已保存公钥指纹，可重复
    #[arg(long)]
    pub public_key: Vec<String>,
    #[arg(long)]
    pub public_key_file: Vec<PathBuf>,
    /// 移除全部公钥；必须提供可用密码，不能删除最后入口
    #[arg(long, conflicts_with_all = ["public_key", "public_key_file"])]
    pub clear: bool,
    /// 使用本机已保存私钥的指纹解锁，可重复
    #[arg(long)]
    pub private_key: Vec<String>,
    #[arg(long)]
    pub password_env: Option<String>,
    #[arg(long)]
    pub password_file: Option<PathBuf>,
    #[arg(long)]
    pub password_stdin: bool,
}

pub fn access(ctx: &Ctx<'_>, args: &AccessArgs) -> Result<()> {
    let private = private_keys(ctx, &args.private_key)?;
    let source = PasswordSource { env: args.password_env.clone(), file: args.password_file.clone(), stdin: args.password_stdin };
    let password = if private.is_empty() || !source.is_interactive() { Some(Zeroizing::new(read_password(&source, "解锁密码", false)?)) } else { None };
    let (salt, cipher, argon2) = object_params(&args.path)?;
    let keks: Vec<Kek> = password.as_ref().map(|pw| Kek::from_password(pw, &salt, argon2).map(|k| vec![k])).transpose()?.unwrap_or_default();
    if args.list {
        let keys = if args.path.is_dir() {
            let blob = std::fs::read(args.path.join(omy_core::dirsidecar::KEYS_SIDECAR))?;
            let (dk, _) = omy_core::dirsidecar::open_sidecar_with_keys(&blob, &keks, &private, &salt, cipher)?;
            omy_core::dirsidecar::sidecar_public_keys(&blob, &dk)?
        } else {
            let head = omy_core::scan::read_header_area(&args.path)?;
            omy_core::file::open_with_keys(&head, &keks, &private)?.public_keys()?
        };
        let keys: Vec<String> = keys.iter().map(|key| key.to_text()).collect();
        ctx.out.result("", &serde_json::json!({ "public_keys": keys }));
        for key in keys { ctx.out.info(&key); }
        return Ok(());
    }
    let public = public_keys(ctx, &args.public_key, &args.public_key_file)?;
    if public.is_empty() && !args.clear { bail!("请指定公钥集合、--list 或 --clear，不默认清除授权"); }
    if args.path.is_dir() {
        let report = omy_core::tree::rewrite_tree_public_keys(&args.path, &keks, &private, &public, &salt, cipher, argon2)?;
        ctx.out.result("", &serde_json::json!({ "changed": report.changed, "failed": report.failed }));
        if !report.is_complete() { bail!("公钥访问部分改写失败，请按报告重试；成功文件已生效"); }
    } else {
        omy_core::file::rewrite_key_access_file(&args.path, &keks, &private, &public)?;
        ctx.out.result("", &serde_json::json!({ "path": args.path, "public_keys": public.iter().map(|key| key.to_text()).collect::<Vec<_>>(), "changed": 1 }));
    }
    ctx.out.success("公钥访问已保存，载荷未重加密；不能收回旧副本");
    Ok(())
}

/// v2 边车优先，自描述空树也可工作；v1 仍从样本取参数。
pub fn object_params(path: &Path) -> Result<([u8; 16], omy_core::crypto::CipherId, omy_core::crypto::Argon2Params)> {
    if path.is_dir() {
        let blob = std::fs::read(path.join(omy_core::dirsidecar::KEYS_SIDECAR))?;
        if blob.get(8) == Some(&omy_core::dirsidecar::SIDECAR_VERSION_PUBLIC) {
            let params = omy_core::dirsidecar::public_sidecar_params(&blob)?;
            return Ok((params.vault_salt, params.cipher, params.argon2));
        }
        let sample = omy_core::tree::find_any_file(path).ok_or_else(|| anyhow::anyhow!("旧版空树没有可读取的密码参数"))?;
        return object_params(&sample);
    }
    let header = omy_core::file::peek_header(&omy_core::scan::read_header_area(path)?)?;
    Ok((header.vault_salt, header.cipher_id, header.argon2_params()))
}
