//! 飞书登录的终端外壳；协议、加密存档和位置注册全部复用 omy-remote。
use std::path::PathBuf;
use std::io::IsTerminal;
use anyhow::Result;
use clap::{Args, Subcommand};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;
use super::Ctx;
use omy_remote::feishu::{auth::{AppCredentials, OAuthClient}, register};

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// 用自己的 App ID／App Secret 设备授权；只输出官方链接，不开回调端口
    Login(LoginArgs),
    /// 授权前查询自身应用的用户权限；不发设备授权、不保存登录态
    AppCheck(LoginArgs),
    /// 检查实际授权与根目录读取权限；不创建测试文件，不自动开通权限
    Check(super::NameArgs),
    /// 使用本机保存的应用凭据重新授权已有位置，保持原根目录与只读/可写配置
    Reauthorize(ReauthorizeArgs),
}
#[derive(Debug, Args)]
pub struct ReauthorizeArgs {
    pub place: String,
    /// 兼容旧脚本；当前权限查询受限时可直接生成指定范围的授权链接
    #[arg(long, hide=true)]
    pub app_permissions_checked: bool,
}
#[derive(Debug, Args)]
pub struct LoginArgs {
    /// 飞书自建应用的公开 App ID
    #[arg(long)]
    pub app_id: String,
    /// 位置显示名，留空取账号名
    #[arg(long, default_value="")]
    pub name: String,
    /// 普通文件夹 token 或飞书 /drive/folder/ 链接，留空为我的云盘
    #[arg(long, default_value="")]
    pub root_folder: String,
    /// 请求写入权限，未指定时只读
    #[arg(long)]
    pub writable: bool,
    /// 兼容旧脚本；当前权限查询受限时可直接生成指定范围的授权链接
    #[arg(long, hide=true)]
    pub app_permissions_checked: bool,
    /// App Secret 从环境变量读取，传变量名而非秘密值
    #[arg(long, conflicts_with_all=["app_secret_file","app_secret_stdin"])]
    pub app_secret_env: Option<String>,
    /// App Secret 从文件首行读取
    #[arg(long, conflicts_with_all=["app_secret_env","app_secret_stdin"])]
    pub app_secret_file: Option<PathBuf>,
    /// App Secret 从标准输入首行读取
    #[arg(long, conflicts_with_all=["app_secret_env","app_secret_file"])]
    pub app_secret_stdin: bool,
}
pub fn run(ctx: &Ctx, cmd: &Cmd) -> Result<()> {
    match cmd { Cmd::Login(args) => login(ctx,args,false), Cmd::AppCheck(args)=>login(ctx,args,true), Cmd::Check(args) => check(ctx,args), Cmd::Reauthorize(args) => reauthorize(ctx,args) }
}
fn login(ctx: &Ctx, args: &LoginArgs, check_only: bool) -> Result<()> {
    let config = register::config_path(ctx.config_path)?;
    let root = register::root_folder(&args.root_folder)?;
    let source=crate::password::PasswordSource { env:args.app_secret_env.clone(),file:args.app_secret_file.clone(),stdin:args.app_secret_stdin };
    let secret=Zeroizing::new(crate::password::read_password(&source,"飞书应用 App Secret",false)?);
    let text=std::str::from_utf8(&secret)?;
    let app=AppCredentials::new(args.app_id.clone(),text.to_owned())?;
    let rt=super::rt()?;
    if check_only {
        let report=rt.block_on(OAuthClient::new()?.preflight(&app,args.writable))?;
        ctx.out.result(&format!("应用检查：{:?}，{}\n授权范围：{}\n开通入口：{}",report.state,report.reason,report.requested_scopes.join(" / "),report.permission_url),&serde_json::to_value(&report)?);
        return Ok(());
    }
    rt.block_on(authorize(ctx, &config, app, &args.name, &root, args.writable, None,args.app_permissions_checked))
}

fn check(ctx: &Ctx, args: &super::NameArgs) -> Result<()> {
    let config = register::config_path(ctx.config_path)?;
    let saved = super::find_place(&omy_config::Config::load_from(&config)?, &args.place)?;
    let store = register::store(&saved, &config)?;
    let report = super::rt()?.block_on(store.permission_report())?;
    let human = format!("目录读取：{}；配置：{}；自动刷新：{}\n{}\n上传/下载资源权限仍由飞书逐次检查，未创建测试文件。",
        report.directory_access, if report.configured_writable {"可写"} else {"只读"}, report.refresh_granted,
        report.checks.iter().map(|c| format!("{}: {}", c.operation, if c.granted {"已授权"} else {"缺少授权"})).collect::<Vec<_>>().join("\n"));
    if let Some(issue) = &report.issue { ctx.out.info(&issue.to_string()); }
    ctx.out.result(&human, &serde_json::to_value(&report)?);
    if !ctx.out.is_json() && let Some(qr) = report.issue.as_ref().and_then(|i| i.qr.as_ref()) {
        eprintln!("{}", super::qrterm::render_with_quiet(qr, super::qrterm::choose_mode(std::io::stderr().is_terminal()), 4));
    }
    // 0 表示诊断已完成，不表示全部权限已具备；脚本检查 checks/issue。
    Ok(())
}
fn reauthorize(ctx: &Ctx, args: &ReauthorizeArgs) -> Result<()> {
    let config = register::config_path(ctx.config_path)?;
    let saved = super::find_place(&omy_config::Config::load_from(&config)?, &args.place)?;
    let store = register::store(&saved, &config)?;
    super::rt()?.block_on(async {
        let app = store.session().ok_or_else(|| anyhow::anyhow!("请重新添加飞书位置"))?.app_credentials().await?;
        authorize(ctx, &config, app, &saved.name, &store.config().identity.root_folder, saved.writable, Some(&store.config().identity.account_id),args.app_permissions_checked).await
    })
}
#[allow(clippy::too_many_arguments)]
async fn authorize(ctx: &Ctx<'_>, config: &std::path::Path, app: AppCredentials, name: &str, root: &str, writable: bool, expected_account: Option<&str>,manually_checked:bool) -> Result<()> {
    let oauth=OAuthClient::new()?;
    let report=oauth.preflight(&app,writable).await?;
    report.require_confirmation(manually_checked)?;
    let device=oauth.begin_with_scope(&app,&report.oauth_scope()).await.map_err(|e| omy_remote::feishu::auth::at_stage(e, "device_request"))?;
    eprintln!("请在浏览器完成飞书授权（{}秒有效）\n{}\n验证码 {}\n正在等待授权，Ctrl+C 可取消。",device.prompt.expires_in,device.prompt.verification_uri,device.prompt.user_code);
    let cancel=CancellationToken::new();
    let signal=cancel.clone();
    let job=tokio::spawn(async move { if tokio::signal::ctrl_c().await.is_ok() { signal.cancel(); } });
    let result=oauth.poll(&app,&device,&cancel).await;
    job.abort();
    let tokens=result.map_err(|e| omy_remote::feishu::auth::at_stage(e, "token_poll"))?;
    omy_remote::feishu::permissions::require_login(&tokens, &app.app_id, writable)?;
    let account=oauth.account(&tokens, &app.app_id).await?;
    if expected_account.is_some_and(|id| id != account.account_id) { anyhow::bail!("重新授权的账号与原位置不同，原位置未改动；请使用原账号或另行添加位置"); }
    let saved=register::save(config,app,account,tokens,name,root,writable).await.map_err(|e| omy_remote::feishu::auth::at_stage(e, "save"))?;
    ctx.out.result(&format!("已授权飞书位置 {}（{}）",saved.name,if writable {"可写，文件夹权限由服务端检查"}else{"只读"}),
        &serde_json::json!({"id":saved.id,"name":saved.name,"kind":saved.kind,"writable":saved.writable,"session_saved":true}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use crate::Cli;
    /// 不这样会怎样：新命令不可达或允许 App Secret 明文参数进入进程列表。
    #[test]
    fn login_is_reachable_and_secret_channels_are_exclusive() {
        assert!(Cli::try_parse_from(["omy","remote","feishu","app-check","--app-id","cli_test","--app-secret-env","SECRET"]).is_ok(), "首次连接也必须可诊断而不授权");
        assert!(Cli::try_parse_from(["omy","remote","feishu","login","--app-id","cli_test","--app-secret-env","SECRET","--app-permissions-checked"]).is_ok(), "旧脚本参数需兼容，当前授权不依赖人工声明");
        assert!(Cli::try_parse_from(["omy","remote","feishu","check","fs-test"]).is_ok(), "诊断必须可脚本化");
        assert!(Cli::try_parse_from(["omy","remote","feishu","reauthorize","fs-test"]).is_ok(), "已有位置需要无秘密参数的重授权入口");
        assert!(Cli::try_parse_from(["omy","remote","feishu","login","--app-id","cli_test","--app-secret-env","SECRET","--writable"]).is_ok(),"CLI 必须可达");
        assert!(Cli::try_parse_from(["omy","remote","feishu","login","--app-id","cli_test","--app-secret","secret"]).is_err(),"秘密不能放参数");
        assert!(Cli::try_parse_from(["omy","remote","feishu","login","--app-id","cli_test","--app-secret-env","SECRET","--app-secret-stdin"]).is_err(),"通道互斥不能静默择一");
    }
}
