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
    /// 只凭 App ID 输出一键开通权限链接（含读取应用信息的管理权限），不需要 App Secret
    PermissionLink(PermissionLinkArgs),
}
#[derive(Debug, Args)]
pub struct PermissionLinkArgs {
    /// 飞书自建应用的公开 App ID
    #[arg(long)]
    pub app_id: String,
    /// 连同上传、建目录、删除所需权限一起开通
    #[arg(long)]
    pub writable: bool,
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
    match cmd { Cmd::Login(args) => login(ctx,args,false), Cmd::AppCheck(args)=>login(ctx,args,true), Cmd::Check(args) => check(ctx,args), Cmd::Reauthorize(args) => reauthorize(ctx,args), Cmd::PermissionLink(args) => permission_link(ctx,args) }
}
/// GUI「一键开通权限」的终端版：scope 组合与链接都由 omy-remote 生成，两端不各拼一份。
fn permission_link(ctx: &Ctx, args: &PermissionLinkArgs) -> Result<()> {
    use omy_remote::feishu::permissions::{permission_url, setup_scopes};
    let scopes = setup_scopes(args.writable);
    let url = permission_url(&args.app_id, &scopes)?;
    // 只开通权限不够：用户身份授权要求账号在已发布版本的可用范围内，否则授权页显示「当前账号无法使用」
    ctx.out.result(&format!("在飞书开发者后台开通以下权限，再到「版本管理与发布」发布一个可用范围包含你自己的版本，然后运行 app-check 检查：\n{}\n开通入口：{url}", scopes.join("\n")), &serde_json::json!({"app_id": args.app_id, "scopes": scopes, "permission_url": url}));
    if !ctx.out.is_json() && let Ok(qr) = omy_remote::telegram::encode_matrix(&url) {
        eprintln!("{}", super::qrterm::render_with_quiet(&qr, super::qrterm::choose_mode(std::io::stderr().is_terminal()), 4));
    }
    Ok(())
}
/// app-check 的人类可读输出：与 GUI 一样逐项列出 ✓/✕，查不到清单时标 ?，不把「未知」说成「未开通」。
fn app_check_text(report: &omy_remote::feishu::preflight::AppPreflight) -> String {
    use omy_remote::feishu::preflight::CheckState;
    let state = match report.state { CheckState::Ready => "权限已就绪", CheckState::Missing => "缺少权限", CheckState::Unavailable => "无法自动检查" };
    let rows = report.requested_scopes.iter().filter(|s| s.as_str() != "offline_access").map(|scope| {
        let mark = if report.state == CheckState::Unavailable { "?" } else if report.enabled_user_scopes.contains(scope) { "✓" } else { "✕" };
        let op = omy_remote::feishu::permissions::operation_of(scope).map_or(String::new(), |o| format!("{} ", operation_label(o)));
        format!("  {mark} {op}{scope}")
    }).collect::<Vec<_>>().join("\n");
    let hint = match report.reason {
        "management_scope_required" => "\n应用还没开通「获取应用信息」（application:application:self_manage），读不到权限清单；用下面的入口连同它一起开通。",
        "work_scope_missing" => "\n标 ✕ 的权限还没开通。",
        "app_unavailable" => "\n应用已停用，请先在开发者后台启用。",
        "app_info_rejected" => "\n飞书拒绝了权限清单查询（错误码见 JSON 的 code）。可以直接 login，由飞书页面校验。",
        _ => "",
    };
    format!("应用检查：{state}（{}）\n{rows}{hint}\n开通入口：{}", report.reason, report.permission_url)
}
fn operation_label(op: &str) -> &'static str {
    match op { "list" => "列目录", "download" => "下载文件", "upload" => "上传文件", "create_dir" => "新建文件夹", "delete" => "删除文件或文件夹", "root_meta" => "读取根目录信息", _ => "" }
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
        ctx.out.result(&app_check_text(&report),&serde_json::to_value(&report)?);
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
        assert!(Cli::try_parse_from(["omy","remote","feishu","permission-link","--app-id","cli_test","--writable"]).is_ok(), "一键开通入口不能要求 App Secret");
    }

    use super::app_check_text;
    use omy_remote::feishu::preflight::{AppPreflight, CheckState};

    fn report(state: CheckState, reason: &'static str, enabled: &[&str]) -> AppPreflight {
        AppPreflight { state, reason, app_id: "cli_test".into(),
            requested_scopes: vec!["space:document:retrieve".into(), "drive:file:download".into(), "offline_access".into()],
            enabled_user_scopes: enabled.iter().map(|s| (*s).to_owned()).collect(), refresh_enabled: None, app_status: Some(1),
            http_status: 200, code: 0, permission_url: "https://open.feishu.cn/app/cli_test/auth".into(), issue: None }
    }

    /// 不这样会怎样：查不到清单时 CLI 把每项标成 ✕，用户以为确认没开通，反复去后台开通同一批权限。
    #[test]
    fn app_check_marks_unknown_as_question_not_missing() {
        let text = app_check_text(&report(CheckState::Unavailable, "management_scope_required", &[]));
        assert!(text.contains("? 列目录") && !text.contains('✕'), "查不到不等于没开通：{text}");
        assert!(text.contains("application:application:self_manage"), "必须说出缺的是哪个管理权限");
    }

    /// 不这样会怎样：缺一项也只打印一行笼统状态，用户不知道该开通哪一个。
    #[test]
    fn app_check_lists_each_scope() {
        let text = app_check_text(&report(CheckState::Missing, "work_scope_missing", &["space:document:retrieve"]));
        assert!(text.contains("✓ 列目录 space:document:retrieve"), "{text}");
        assert!(text.contains("✕ 下载文件 drive:file:download"), "{text}");
        assert!(!text.contains("offline_access"), "刷新权限不是工作权限，不进清单");
    }
}
