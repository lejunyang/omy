//! 远程位置（WebDAV）命令。
//!
//! # 边界
//!
//! 本阶段只做 **WebDAV 纵向切片**：位置注册/浏览/上传/下载/跨位置复制/缓存管理。
//! Telegram 位置的长连接、二维码登录属于另一套，CLI 本阶段不碰——
//! 遇到 Telegram 记录会明确报错而不是静默跳过。
//!
//! # 与 GUI 共用什么
//!
//! 位置的配置落盘、密码信封的封/解、厂商串都在
//! [`omy_remote::placebook`]，GUI 与 CLI 同一份：命令行加的位置 GUI 认得出，
//! GUI 加的位置命令行解得了密码。
//!
//! # 退出码
//!
//! 成功为 0；参数用法错误由 clap 报 2；其余远程操作失败统一为 1（`GENERAL_ERROR`），
//! 错误细节在 stderr / `--json` 的 `error.message` 里。这样脚本可按退出码区分
//! 「用法错」与「跑起来了但失败了」，不必解析中文文案。

pub mod cache;
pub mod files;
pub mod feishu;
pub mod qrterm;
mod stores;
pub mod telegram;
pub mod virt;

use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::{Context as _, Result, anyhow, bail};
use clap::{Args, Subcommand};
use omy_config::{Config, SavedPlace};
use omy_remote::telegram::session;
use omy_remote::{placebook, RemoteStore};
use serde_json::{Value, json};

use crate::password::{PasswordSource, read_password};
use omy_remote::webdav::WebDavStore;
use super::Ctx;

/// 远程位置子命令。
#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// 列出已注册的远程位置
    List,
    /// 显示一个位置的连接信息（不含密码）
    Show(ShowArgs),
    /// 添加一个 WebDAV 位置并保存到配置
    AddWebdav(AddWebdavArgs),
    /// 修改 WebDAV 位置的地址、用户名、密码或读写权限
    EditWebdav(EditWebdavArgs),
    /// 移除一个位置（只删注册，不删云端文件）
    Remove(NameArgs),
    /// 重命名一个位置（只改本地显示名，不碰服务端）
    Rename(RenameArgs),
    /// 列出远程目录内容
    Ls(files::LsArgs),
    /// 上传本地文件或整个目录到远程目录
    Upload(files::UploadArgs),
    /// 下载远程文件到本地
    Download(files::DownloadArgs),
    /// 在两个位置之间复制远程文件
    Copy(files::CopyArgs),
    /// 创建远程目录（缺失的中间层级一并创建）
    Mkdir(files::MkdirArgs),
    /// 删除远程文件或目录（不可恢复）
    Delete(files::DeleteArgs),
    /// 移动/重命名远程条目（同目录内改名）
    Move(files::MoveArgs),
    /// 远程单文件 .omy 直接流式解密到本地目录
    Decrypt(files::DecryptArgs),
    /// Telegram 账号扫码登录与位置管理
    #[command(subcommand)]
    Telegram(telegram::Cmd),
    /// 飞书自建应用设备授权，无回调，仅普通文件与文件夹
    #[command(subcommand)]
    Feishu(feishu::Cmd),
    /// 虚拟远程位置（本地收藏夹）：位置/文件夹/引用的脚本化管理，不发网络请求
    #[command(subcommand)]
    Virtual(virt::Cmd),
    /// 密文块缓存管理
    #[command(subcommand)]
    Cache(cache::Cmd),
}

/// `omy remote show <位置>` / `remove <位置>`。
#[derive(Debug, Args)]
pub struct NameArgs {
    /// 位置 id（如 p1）或显示名
    pub place: String,
}

/// `omy remote show <位置>`。
#[derive(Debug, Args)]
pub struct ShowArgs {
    /// 位置 id（如 p1）或显示名
    pub place: String,
}

/// `omy remote rename <位置> <新名字>`。
#[derive(Debug, Args)]
pub struct RenameArgs {
    /// 位置 id（如 p1）或显示名
    pub place: String,
    /// 新的显示名
    pub name: String,
}

/// `omy remote add-webdav <名字> --url ...`。
#[derive(Debug, Args)]
pub struct AddWebdavArgs {
    /// 位置显示名（可重复，仅作本地标签）
    pub name: String,
    /// WebDAV 根地址，如 https://dav.example.com/dav
    #[arg(long, value_name = "URL")]
    pub url: String,
    /// 用户名（匿名访问留空）
    #[arg(long, value_name = "USER")]
    pub user: Option<String>,
    /// 只允许读取（默认可写）
    #[arg(long)]
    pub read_only: bool,
    /// 服务端厂商：generic 或 nextcloud
    #[arg(long, value_name = "NAME", default_value = "generic")]
    pub vendor: String,
    /// 匿名访问（不存用户名/密码；与任何 --password-* 互斥）
    #[arg(long)]
    pub anonymous: bool,

    /// 从环境变量读取密码（传变量名，不是值）
    #[arg(long, value_name = "VAR")]
    pub password_env: Option<String>,
    /// 从文件读取密码首行
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// 从标准输入读取密码
    #[arg(long)]
    pub password_stdin: bool,
}

/// `omy remote edit-webdav <位置> ...`。没给的项保持原样。
#[derive(Debug, Args)]
pub struct EditWebdavArgs {
    /// 位置 id（如 p1）或显示名
    pub place: String,
    /// 新的显示名
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// 新的 WebDAV 根地址。换到另一台服务器时必须重新给密码
    #[arg(long, value_name = "URL")]
    pub url: Option<String>,
    /// 新的用户名
    #[arg(long, value_name = "USER")]
    pub user: Option<String>,
    /// 改成只读
    #[arg(long, conflicts_with = "writable")]
    pub read_only: bool,
    /// 改成可写
    #[arg(long)]
    pub writable: bool,
    /// 服务端厂商：generic 或 nextcloud
    #[arg(long, value_name = "NAME")]
    pub vendor: Option<String>,
    /// 重新输入密码（交互式）
    #[arg(long)]
    pub ask_password: bool,
    /// 改成匿名访问，删除已存的密码
    #[arg(long, conflicts_with = "ask_password")]
    pub anonymous: bool,

    /// 从环境变量读取新密码（传变量名，不是值）
    #[arg(long, value_name = "VAR")]
    pub password_env: Option<String>,
    /// 从文件读取新密码首行
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// 从标准输入读取新密码
    #[arg(long)]
    pub password_stdin: bool,
}

/// 分发。
pub fn run(ctx: &Ctx, cmd: &Cmd) -> Result<()> {
    match cmd {
        Cmd::List => list(ctx),
        Cmd::Show(a) => show(ctx, a),
        Cmd::AddWebdav(a) => add_webdav(ctx, a),
        Cmd::EditWebdav(a) => edit_webdav(ctx, a),
        Cmd::Remove(a) => remove(ctx, a),
        Cmd::Rename(a) => rename(ctx, a),
        Cmd::Ls(a) => files::ls(ctx, a),
        Cmd::Upload(a) => files::upload(ctx, a),
        Cmd::Download(a) => files::download(ctx, a),
        Cmd::Copy(a) => files::copy(ctx, a),
        Cmd::Mkdir(a) => files::mkdir(ctx, a),
        Cmd::Delete(a) => files::delete(ctx, a),
        Cmd::Move(a) => files::r#move(ctx, a),
        Cmd::Decrypt(a) => files::decrypt(ctx, a),
        Cmd::Telegram(c) => telegram::run(ctx, c),
        Cmd::Feishu(c) => feishu::run(ctx, c),
        Cmd::Virtual(c) => virt::run(ctx, c),
        Cmd::Cache(c) => cache::run(ctx, c),
    }
}

/// 建一个 tokio runtime（与 share 命令同一模式：只在需要网络的命令里建）。
fn rt() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("无法创建异步运行时")
}

/// 按 id 精确匹配，再按显示名唯一匹配，解析一个位置。
///
/// id 优先：显示名可以重复、可以改，id 才是稳定标识。名字撞了要如实报错，
/// 而不是随便挑一个——拿错位置去删/传文件是难以察觉的数据错误。
fn find_place(cfg: &Config, needle: &str) -> Result<SavedPlace> {
    let places = &cfg.remote.places;
    if let Some(sp) = places.iter().find(|p| p.id == needle) {
        return Ok(sp.clone());
    }
    let hits: Vec<&SavedPlace> = places.iter().filter(|p| p.name == needle).collect();
    match hits.len() {
        0 => bail!("找不到位置 {needle:?}（用 `omy remote list` 查看已注册位置）"),
        1 => Ok(hits
            .into_iter()
            .next()
            .expect("恰好一个命中")
            .clone()),
        n => {
            let ids: Vec<&str> = hits.iter().map(|p| p.id.as_str()).collect();
            bail!("位置名 {needle:?} 对应 {n} 个位置，请改用 id：{}", ids.join(", "))
        }
    }
}

/// 从一条配置记录连接出可用的驱动。
///
/// WebDAV 不发网络（构造即得）；Telegram 必须真的连上去，所以是异步的。
/// 统一返回 [`stores::AnyStore`]，文件命令不必区分两种驱动。
///
/// `password` 是本进程现场拿到的位置密码（仅 per-place 加密的 Telegram 位置需要，
/// 未加密位置传 `None`）。
///
/// `config_path` 是 CLI `--config` 显式指定的配置文件路径。Telegram 建连要用的
/// 应用身份（api_id/api_hash）与代理都从这个**同一文件**解析——绝不能退回默认配置，
/// 否则位置清单来自 `--config` 文件、登录态却拿默认配置里的 api_id 去连，
/// 服务端因 session 信封绑定的是另一个 api_id 而拒绝。
pub(crate) async fn connect_store(
    sp: &SavedPlace,
    password: Option<&[u8]>,
    config_path: Option<&std::path::Path>,
) -> Result<stores::AnyStore> {
    stores::connect_store(sp, password, config_path).await
}

// ---- 位置密码的统一安全通道 ----

/// 位置密码安全通道（flatten 到单位置文件命令：ls/upload/download/mkdir/delete/move/cache pin|unpin）。
///
/// 三条通道互斥，复用 [`PasswordSource`] 校验。**绝不出现 `--password <明文>`**
/// （在 main.rs 就被拦）。注意这是「位置 session 密码」，与 `.omy` 文件密码是两码事。
#[derive(Debug, Args, Default, Clone)]
pub struct PlacePasswordArgs {
    /// 位置密码（仅 per-place 加密的 Telegram 位置需要）：从环境变量读取（传变量名，不是值）
    #[arg(long, value_name = "VAR")]
    pub password_env: Option<String>,
    /// 位置密码：从文件读取首行
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// 位置密码：从标准输入读取
    #[arg(long)]
    pub password_stdin: bool,
}

impl PlacePasswordArgs {
    /// 转成底层读取通道。
    pub fn source(&self) -> PasswordSource {
        PasswordSource {
            env: self.password_env.clone(),
            file: self.password_file.clone(),
            stdin: self.password_stdin,
        }
    }
}

/// 这个位置本次连接是否真的需要现场密码。
///
/// 判定顺序（与 `telegram status` 同口径）：
/// - WebDAV → 永远 false（密码由本机凭据库信封解开，与现场输入无关）。
/// - Telegram 未加密 → false。
/// - Telegram 已加密但本机机器 KEK 能开 → false（用户无感，不提示）。
/// - 已加密且机器 KEK 开不了 → true（才需要隐藏交互或 `--password-*`）。
pub(crate) fn place_needs_password(sp: &SavedPlace) -> Result<bool> {
    if sp.kind != "telegram" {
        return Ok(false);
    }
    if !session::is_encrypted(&sp.id)? {
        return Ok(false);
    }
    let machine: Vec<_> = session::machine_fallback_kek().into_iter().collect();
    Ok(!session::place_unlocked_with_keks(&sp.id, &machine)?)
}

/// 解析一个位置本次连接要用的现场密码（单位置命令用这个）。
///
/// 关键：先探测「到底要不要密码」。不需要时直接 `Ok(None)`——**不提示、也不消费
/// stdin**（否则对未加密位置误读 stdin 会吃掉后面真正要用 stdin 的东西）。
pub(crate) fn resolve_place_password(
    sp: &SavedPlace,
    pw: &PlacePasswordArgs,
) -> Result<Option<Vec<u8>>> {
    let needs = place_needs_password(sp)?;
    resolve_place_password_if(sp, pw, needs)
}

/// `resolve_place_password` 的内部版：调用方已自己算过 `needs`（copy 要两端一起算）。
pub(crate) fn resolve_place_password_if(
    sp: &SavedPlace,
    pw: &PlacePasswordArgs,
    needs: bool,
) -> Result<Option<Vec<u8>>> {
    if !needs {
        return Ok(None);
    }
    let src = pw.source();
    src.validate()?;
    // 走到这里 = 这个位置真的要密码。
    // 显式通道（env/file/stdin）：read_password 自己负责非 TTY 报错与错误提示。
    if !src.is_interactive() {
        return Ok(Some(read_password(
            &src,
            &format!("位置 {} 密码", sp.id),
            false,
        )?));
    }
    // 无通道：有 TTY 就隐藏提示读；非 TTY 立即结构化报错，绝不挂起等 stdin。
    if !std::io::stdin().is_terminal() {
        return Err(RemoteConnErr::place_password_required(sp.id.clone()).into());
    }
    let raw = rpassword::prompt_password(format!("位置 {} 密码: ", sp.id))?;
    if raw.is_empty() {
        bail!("密码不能为空");
    }
    Ok(Some(raw.into_bytes()))
}

/// remote 连接阶段的结构化错误：机器可读 `code` + 退出码，`--json` 下原样输出。
///
/// 与 `virt::VErr` 同型：业务层返回它，经 `anyhow!(e)` 装箱后 `report_error` 仍能
/// 在错误链里下钻到它，于是 `--json error.code` 不再退化成 `GENERAL_ERROR`。
#[derive(Debug)]
pub(crate) struct RemoteConnErr {
    pub(crate) code: &'static str,
    pub(crate) exit: i32,
    pub(crate) message: String,
}

impl RemoteConnErr {
    fn new(code: &'static str, exit: i32, message: impl Into<String>) -> Self {
        Self { code, exit, message: message.into() }
    }

    /// 非 TTY、加密位置、又没给密码通道。
    fn place_password_required(id: String) -> Self {
        Self::new(
            "TG_PLACE_PASSWORD_REQUIRED",
            1,
            format!(
                "位置 {id} 已加密且本机自动解锁失败，但当前没有可交互终端，也未提供密码通道。\n\
                 \n  脚本场景请用 --password-stdin / --password-file <路径> / --password-env <变量名> 之一"
            ),
        )
    }
}

impl std::fmt::Display for RemoteConnErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for RemoteConnErr {}

/// 跨进程互斥地重读最新配置，只对 `places` 做本次那一处改动后写回。
///
/// **不能**拿启动时的配置快照整体覆盖：本进程启动后 GUI 可能又加了/删了位置，
/// 整体回写 `remote.places` 会把那段时间里 GUI 的改动整个冲掉（丢失更新）。
///
/// 整条「读最新 → 改 → 写回」现在都在共享的跨进程锁里完成
/// （[`Config::update`]/[`Config::update_at`]）：锁内重读磁盘最新内容，闭包按 id
/// 改本次那一条，锁内原子写回。早先残留的「重读 → 写回」TOCTOU 窗口（两个
/// 进程卡进同一次读里）由此被锁彻底关闭——这正是数组（`remote.places`）丢失
/// 更新的根因。
fn mutate_places<F>(ctx: &Ctx, f: F) -> Result<()>
where
    F: FnOnce(&mut Vec<SavedPlace>) -> Result<()>,
{
    mutate_remote(ctx, |remote| f(&mut remote.places))
}

/// 同 [`mutate_places`]，但也能改移除过的账号。
fn mutate_remote<F>(ctx: &Ctx, f: F) -> Result<()>
where
    F: FnOnce(&mut omy_config::Remote) -> Result<()>,
{
    match ctx.config_path {
        Some(p) => Config::update_at(p, |fresh| f(&mut fresh.remote))
            .with_context(|| format!("写回配置 {} 失败", p.display()))?,
        None => Config::update(|fresh| f(&mut fresh.remote)).context("写回配置失败")?,
    }
    Ok(())
}

/// 远程块缓存根目录：与 GUI 的 `RemoteCache::resolve_root` 同口径，
/// 否则 CLI 看到的缓存占用和 GUI 设置页对不上。
#[must_use]
fn cache_root(cfg: &Config) -> Option<PathBuf> {
    cfg.remote
        .cache_dir
        .clone()
        .map(PathBuf::from)
        .or_else(omy_config::cache_dir)
        .map(|base| base.join("remote"))
}

/// 把用户给的远程路径规整成 WebDAV 绝对路径（以 / 开头）。
pub(crate) fn abs(path: &str) -> String {
    let t = path.trim();
    if t.starts_with('/') {
        t.to_string()
    } else {
        format!("/{t}")
    }
}

/// 把用户给的远程地址换成驱动认识的写法。
///
/// Telegram 的条目用 id 指代（`tg:<对话>`、`tg:<对话>:<消息>`），不是路径。按路径
/// 补一个斜杠的话，后面怎么解析都是错的。飞书的 `fs:` id 由驱动自己去掉斜杠。
pub(crate) fn remote_id(kind: &str, path: &str) -> String {
    match path.trim() {
        t if kind != "telegram" => abs(t),
        "/" => String::new(),
        t => t.to_owned(),
    }
}

/// 拆成 (父目录, 文件名)，`id` 先经 [`remote_id`] 规整。根目录下的文件父目录为 ""。
///
/// Telegram 的文件 id 不含文件名，此时文件名为空，要用的话向位置去问。
pub(crate) fn parent_name(id: &str) -> (String, String) {
    if let Ok(tg) = omy_remote::telegram::TelegramId::decode(id) {
        return (format!("tg:{}", tg.chat), String::new());
    }
    match id.rsplit_once('/') {
        Some((dir, name)) => (dir.to_owned(), name.to_owned()),
        // 只给了一个对话，没有说文件叫什么
        None => (id.to_owned(), String::new()),
    }
}

// ---- 位置管理 ----

/// `omy remote list`。
fn list(ctx: &Ctx) -> Result<()> {
    let rows: Vec<Value> = ctx
        .cfg
        .remote
        .places
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "kind": p.kind,
                "url": p.url,
                "username": p.username,
                "vendor": p.vendor,
                "writable": p.writable,
                "has_password": p.secret.is_some(),
            })
        })
        .collect();

    let human = if rows.is_empty() {
        String::from("（还没有远程位置，用 `omy remote add-webdav` 添加）")
    } else {
        rows.iter()
            .map(|r| {
                let id = r["id"].as_str().unwrap_or("");
                let name = r["name"].as_str().unwrap_or("");
                let kind = r["kind"].as_str().unwrap_or("");
                let w = if r["writable"].as_bool() == Some(true) { "rw" } else { "ro" };
                format!("{id:<6} {w:<3} {kind:<9} {name}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    ctx.out.result(&human, &json!({ "places": rows }));
    Ok(())
}

/// `omy remote show <位置>`。
fn show(ctx: &Ctx, a: &ShowArgs) -> Result<()> {
    let sp = find_place(ctx.cfg, &a.place)?;
    let value = json!({
        "id": sp.id,
        "name": sp.name,
        "kind": sp.kind,
        "url": sp.url,
        "username": sp.username,
        "vendor": sp.vendor,
        "writable": sp.writable,
        "has_password": sp.secret.is_some(),
        "user_id": sp.user_id,
    });
    let human = format!(
        "{}  {}\n 类型: {}\n 地址: {}\n 用户: {}\n 厂商: {}\n 权限: {}\n 已存密码: {}",
        sp.id,
        sp.name,
        sp.kind,
        sp.url,
        if sp.username.is_empty() { "(匿名)" } else { &sp.username },
        sp.vendor,
        if sp.writable { "读写" } else { "只读" },
        if sp.secret.is_some() { "是" } else { "否" },
    );
    ctx.out.result(&human, &value);
    Ok(())
}

const CLEAR_TEXT_WARNING: &str = "这个地址用的是 http://，用户名、密码和未加密的文件会以明文在网络上传输。\
     除非只在可信的局域网里用，否则请改用 https://";

/// `omy remote add-webdav`。
fn add_webdav(ctx: &Ctx, a: &AddWebdavArgs) -> Result<()> {
    // 密码绝不走 argv（旁路 L12）。匿名是显式、安全的空凭据路径：
    // 只有加了 --anonymous 才允许空密码；普通路径仍走 read_password 的非空约束，
    // 不能因为这里要支持匿名就把全局非空检查放宽（会削弱加密命令）。
    let src = PasswordSource {
        env: a.password_env.clone(),
        file: a.password_file.clone(),
        stdin: a.password_stdin,
    };
    let has_pw_src = src.env.is_some() || src.file.is_some() || src.stdin;
    if a.anonymous && has_pw_src {
        bail!("--anonymous 与 --password-stdin/--password-file/--password-env 互斥：匿名访问不应提供密码");
    }
    let password: String = if a.anonymous {
        // 匿名：不落密码，也不提示交互（非 TTY 也能直接加）
        String::new()
    } else {
        String::from_utf8(read_password(&src, "WebDAV 密码（不加 --anonymous 时必填）", false)?)?
    };

    let vendor = placebook::parse_vendor(&a.vendor);
    let wcfg = omy_remote::webdav::WebDavConfig {
        base_url: a.url.trim().to_string(),
        username: a.user.clone().unwrap_or_default(),
        password,
        writable: !a.read_only,
        vendor,
        ..Default::default()
    };

    // 这时连接还没建立，用户来得及中断
    if wcfg.sends_in_clear() {
        ctx.out.warn(CLEAR_TEXT_WARNING);
    }

    // 先构造客户端：URL 非法在这里就报错，而不是写进配置后第一次浏览才炸。
    let store = WebDavStore::new(wcfg).map_err(|e| anyhow!("WebDAV 地址无效: {e}"))?;
    // 顺手探活：列一次根目录，URL/凭据错了立刻告诉用户，而不是默默存个连不上的位置。
    let rt = rt()?;
    rt.block_on(store.list(""))
        .map_err(|e| anyhow!("连接 WebDAV 失败（未保存位置）: {e}"))?;

    // id 分配与落盘都在「重读后的最新 places」上做，避免与这期间 GUI 新增的位置撞 id
    // 或被快照覆盖。
    let key = placebook::protect_key();
    let mut assigned_id = String::new();
    mutate_places(ctx, |places| {
        let existing: std::collections::HashSet<String> =
            places.iter().map(|p| p.id.clone()).collect();
        let blocked = |id: &str| {
            omy_remote::telegram::session::session_path_of(id)
                .map(|p| p.exists())
                .unwrap_or(false)
        };
        let id = placebook::allocate_place_id(&existing, &blocked);
        let saved = placebook::webdav_to_saved(&id, &a.name, store.config(), key.as_ref());
        places.push(saved);
        assigned_id = id;
        Ok(())
    })?;

    let human = format!("已添加位置 {assigned_id}（{}）", a.name);
    ctx.out.result(&human, &json!({ "id": assigned_id, "name": a.name }));
    Ok(())
}

/// `omy remote edit-webdav`。规则在 [`placebook::edit_webdav`]，与图形界面同一份。
fn edit_webdav(ctx: &Ctx, a: &EditWebdavArgs) -> Result<()> {
    let sp = find_place(ctx.cfg, &a.place)?;
    let src = PasswordSource {
        env: a.password_env.clone(),
        file: a.password_file.clone(),
        stdin: a.password_stdin,
    };
    if a.anonymous && !src.is_interactive() {
        bail!("--anonymous 与 --password-* 互斥：匿名访问不需要密码");
    }
    let password = if a.anonymous {
        Some(String::new())
    } else if a.ask_password || !src.is_interactive() {
        Some(String::from_utf8(read_password(&src, "新的 WebDAV 密码", false)?)?)
    } else {
        None
    };
    let edit = |password| placebook::WebdavEdit {
        name: a.name.clone(),
        url: a.url.clone(),
        username: a.user.clone(),
        password,
        vendor: a.vendor.clone(),
        writable: if a.read_only { Some(false) } else { a.writable.then_some(true) },
    };
    let key = placebook::protect_key();
    let apply = |sp: &mut SavedPlace| {
        placebook::edit_webdav(sp, edit(password.clone()), key.as_ref()).map_err(|e| match e {
            placebook::EditError::PasswordNeeded => {
                anyhow!("{e}：加上 --ask-password，或用 --password-stdin 等方式提供")
            }
            placebook::EditError::NotWebdav => anyhow!("{e}"),
        })
    };

    // 先在副本上改，连得上才写回去
    let mut next = sp.clone();
    let cfg = apply(&mut next)?;
    if cfg.sends_in_clear() {
        ctx.out.warn(CLEAR_TEXT_WARNING);
    }
    let store = WebDavStore::new(cfg).map_err(|e| anyhow!("WebDAV 地址无效: {e}"))?;
    if placebook::connection_changed(&sp, &next) {
        rt()?
            .block_on(store.list(""))
            .map_err(|e| anyhow!("用新的设置连接失败（没有修改）: {e}"))?;
    }
    mutate_places(ctx, |places| {
        let fresh = places
            .iter_mut()
            .find(|p| p.id == sp.id)
            .ok_or_else(|| anyhow!("位置 {} 刚刚被移除了", sp.id))?;
        apply(fresh).map(|_| ())
    })?;
    ctx.out.result(&format!("已修改位置 {}", sp.id), &json!({ "id": sp.id }));
    Ok(())
}

/// `omy remote remove <位置>`。
fn remove(ctx: &Ctx, a: &NameArgs) -> Result<()> {
    let sp = find_place(ctx.cfg, &a.place)?;
    if !ctx.out.confirm(
        format!("将移除位置 {}（{}）。云端文件不受影响。继续？[y/N] ", sp.id, sp.name).as_str(),
        ctx.assume_yes,
    ) {
        bail!("已取消");
    }
    mutate_remote(ctx, |remote| {
        // Telegram 的登录态不在配置里，直接删掉记录的话它会没人认领地留在磁盘上
        if sp.kind == "telegram" {
            omy_remote::telegram::register::detach(remote, &sp.id);
        } else {
            remote.places.retain(|p| p.id != sp.id);
        }
        Ok(())
    })?;
    let human = format!("已移除位置 {}（{}）", sp.id, sp.name);
    ctx.out.result(&human, &json!({ "removed": sp.id }));
    Ok(())
}

/// `omy remote rename <位置> <新名字>`。
fn rename(ctx: &Ctx, a: &RenameArgs) -> Result<()> {
    let sp = find_place(ctx.cfg, &a.place)?;
    mutate_places(ctx, |places| {
        for p in places.iter_mut() {
            if p.id == sp.id {
                p.name = a.name.clone();
            }
        }
        Ok(())
    })?;
    let human = format!("已把位置 {} 改名为 {}", sp.id, a.name);
    ctx.out.result(&human, &json!({ "id": sp.id, "name": a.name }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `find_place` 必须 id 精确优先、名字唯一才接受、撞名报错。
    ///
    /// 不这样会怎样：名字撞了随便挑一个，删/传文件就会落到错误的位置上，
    /// 而操作全程「成功」——这是加密工具里最难发现的一类错。
    #[test]
    fn find_place_resolves_id_and_disambiguates_names() {
        let mut cfg = Config::default();
        cfg.remote.places = vec![
            SavedPlace {
                id: String::from("p1"),
                name: String::from("NAS"),
                kind: String::from("webdav"),
                url: String::from("https://a/"),
                username: String::new(),
                vendor: String::new(),
                writable: true,
                secret: None,
                user_id: None,
            feishu: None,
            },
            SavedPlace {
                id: String::from("p2"),
                name: String::from("NAS"),
                kind: String::from("webdav"),
                url: String::from("https://b/"),
                username: String::new(),
                vendor: String::new(),
                writable: true,
                secret: None,
                user_id: None,
            feishu: None,
            },
        ];
        // id 精确命中
        assert_eq!(find_place(&cfg, "p1").unwrap().url, "https://a/");
        // 撞名必须报错，不能随便挑
        assert!(find_place(&cfg, "NAS").is_err(), "撞名应当报错");
        // 不存在
        assert!(find_place(&cfg, "p99").is_err());
    }

    /// 非 webdav / 非 telegram 的未知类型记录要明确报错，而不是静默造出半截位置。
    ///
    /// 不这样会怎样：遇到不认识的 kind 静默跳过，用户以为连上了其实没连，
    /// 错误要到更后面才冒出来。这里只断言「未知类型被拒」这条纯校验分支——
    /// 真正连网由 stores::connect_store 在 runtime 里做，单测不碰网络。
    #[test]
    fn unknown_kind_is_rejected_locally() {
        let sp = SavedPlace {
            id: String::from("p1"),
            name: String::from("x"),
            kind: String::from("some-future-kind"),
            url: String::new(),
            username: String::new(),
            vendor: String::new(),
            writable: true,
            secret: None,
            user_id: None,
            feishu: None,
        };
        let rt = rt().expect("可建 runtime");
        let res = rt.block_on(connect_store(&sp, None, None));
        assert!(res.is_err(), "未知类型应当被拒");
        assert!(res.unwrap_err().to_string().contains("some-future-kind"));
    }

    fn dummy_place(id: &str, name: &str) -> SavedPlace {
        SavedPlace {
            id: id.to_string(),
            name: name.to_string(),
            kind: String::from("webdav"),
            url: String::from("https://x/"),
            username: String::new(),
            vendor: String::new(),
            writable: true,
            secret: None,
            user_id: None,
            feishu: None,
        }
    }

    /// 复现「启动快照整体覆盖」的丢失更新：磁盘上这期间 GUI 加了 p2，
    /// CLI 用启动快照（只有 p1）整体回写就会把 p2 冲掉。
    ///
    /// 不这样会怎样：两个客户端交替写配置，后写的那个把先写的位置静默删掉，
    /// 用户在 GUI 里看到的位置莫名消失，且没有任何报错。修复要求写前重读磁盘、
    /// 只按 id 改本次那一条——下面断言 p2 在删除 p1 后仍然存在。
    #[test]
    fn mutate_places_does_not_clobber_concurrent_add() {
        let dir = std::env::temp_dir().join(format!("omy_mutate_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");

        // 磁盘上已有 p1 + p2（模拟 GUI 已加了 p2）
        let mut on_disk = Config::default();
        on_disk.remote.places = vec![dummy_place("p1", "old"), dummy_place("p2", "gui-added")];
        on_disk.save_to(&path).unwrap();

        // CLI 启动快照只看到 p1（p2 是启动之后 GUI 才加的）
        let mut stale = Config::default();
        stale.remote.places = vec![dummy_place("p1", "old")];

        let out = crate::output::Out::new(crate::output::Format::Human, false, 0, true);
        let ctx = super::Ctx {
            out: &out,
            cfg: &stale,
            assume_yes: true,
            config_path: Some(path.as_path()),
        };

        // 删除 p1。若用旧的「快照整体覆盖」，写回的就是 [p1] 删完后的空列表，p2 丢失；
        // 新实现重读磁盘后只删 p1，p2 应保留。
        mutate_places(&ctx, |places| {
            places.retain(|p| p.id != "p1");
            Ok(())
        })
        .unwrap();

        let after = Config::load_from(&path).unwrap();
        let ids: Vec<&str> = after.remote.places.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["p2"], "GUI 新增的 p2 不能被 CLI 的快照覆盖冲掉: {ids:?}");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// WebDAV 位置永远不需要现场密码（密码由本机凭据库信封解）。
    ///
    /// 不这样会怎样：对 WebDAV 位置误判成「需要密码」，脚本里没给 --password-*
    /// 就被非 TTY 报错挡住——而 WebDAV 压根不该碰密码。
    #[test]
    fn webdav_place_never_needs_password() {
        let sp = dummy_place("p1", "nas");
        assert!(!place_needs_password(&sp).unwrap(), "WebDAV 不应需要位置密码");
    }

    /// 不需要密码的位置：解析器返回 None，且**不消费 stdin**。
    ///
    /// 不这样会怎样：即使位置是 WebDAV/未加密，解析器仍去读 stdin，把后面命令真正
    /// 要用的输入吃掉。这里没给任何 stdin 输入、又是非 TTY 环境——若它真去读 stdin，
    /// read_password 会在「非 TTY 无通道」处报错；返回 Ok(None) 即证明它提前短路了。
    #[test]
    fn unencrypted_place_resolver_touches_nothing() {
        let sp = dummy_place("p1", "nas");
        let pw_args = PlacePasswordArgs {
            password_env: None,
            password_file: None,
            password_stdin: true, // 故意标 stdin：不需要密码时也不该读它
        };
        let got = resolve_place_password(&sp, &pw_args).unwrap();
        assert!(got.is_none(), "WebDAV 不应产出任何密码");
    }

    /// RemoteConnErr 的结构化 code/exit 字段稳定，供 --json 下钻。
    #[test]
    fn remote_conn_err_fields_are_stable() {
        let e = RemoteConnErr::place_password_required("p1".to_string());
        assert_eq!(e.code, "TG_PLACE_PASSWORD_REQUIRED");
        assert_eq!(e.exit, 1);
        assert!(e.message.contains("p1"));
    }
}
