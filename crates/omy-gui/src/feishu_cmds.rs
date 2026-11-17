//! 飞书设备授权 IPC：界面只拿官方链接/验证码和流程句柄，不拿令牌或 App Secret。
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio_util::sync::CancellationToken;
use zeroize::{Zeroize, ZeroizeOnDrop};
use omy_remote::feishu::{auth::{AppCredentials, DeviceAuthorization, DevicePrompt, OAuthClient}, register};
use crate::commands::{CmdError, CmdResult};
use crate::places::PlaceRegistry;

struct CheckedApp {
    app: AppCredentials,
    label: String,
    root: String,
    writable: bool,
    expected_account: Option<String>,
    report: omy_remote::feishu::preflight::AppPreflight,
    expires: std::time::Instant,
}

struct Pending {
    app: AppCredentials,
    device: DeviceAuthorization,
    label: String,
    root: String,
    writable: bool,
    cancel: CancellationToken,
    finishing: AtomicBool,
    expected_account: Option<String>,
}
/// 一次只能存在一条飞书授权，防重复点击创建多条待授权凭据。
#[derive(Default)]
pub struct LoginState {
    pending: Mutex<HashMap<String,Arc<Pending>>>,
    checked: Mutex<HashMap<String,Arc<CheckedApp>>>,
    start_gate: tokio::sync::Mutex<()>,
    commit_gate: tokio::sync::Mutex<()>,
}
impl LoginState {
    fn cancel_all(&self) {
        if let Ok(mut checked) = self.checked.lock() {checked.clear();}
        if let Ok(mut entries) = self.pending.lock() {
            for pending in entries.values() { pending.cancel.cancel(); }
            entries.clear();
        }
    }
    pub async fn clear(&self) {
        // 锁定必须等已进入提交阶段的授权落盘，再清未提交流程；不能只关前端。
        let _start = self.start_gate.lock().await;
        let _commit = self.commit_gate.lock().await;
        self.cancel_all();
    }
}
/// 飞书授权共享状态。
pub type SharedLogin = Arc<LoginState>;

/// 只短暂接收 App Secret，不派生 Debug，输入退出作用域立即清零。
#[derive(serde::Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(rename_all="camelCase")]
pub struct LoginRequest {
    app_id: String,
    app_secret: String,
    name: String,
    root_folder: String,
    writable: bool,
    #[serde(default)]
    place_id: Option<String>,
    #[serde(default)]
    app_permissions_checked: bool,
    #[serde(default)]
    check_handle: Option<String>,
}
/// 授权开始返回的公开信息。
#[derive(serde::Serialize)]
pub struct LoginStarted { handle: String, prompt: DevicePrompt }
/// 应用检查的公开结果；应用秘密只留在有期限的 Rust 句柄中。
#[derive(serde::Serialize)]
pub struct AppChecked {handle:String, report:omy_remote::feishu::preflight::AppPreflight}
pub(crate) fn emit_permission(app: &tauri::AppHandle, error: &CmdError, place_id: &str) {
    use tauri::Emitter;
    if error.code == "feishu_permission_required" {
        let _ = app.emit("feishu://permission", serde_json::json!({"issue":error.params.get("permission_issue"),"placeId":place_id}));
    }
}
pub(crate) fn permission_error(e: &omy_remote::Error) -> Option<CmdError> {
    match e {
        omy_remote::Error::FeishuPermission(issue) => Some(CmdError::with("feishu_permission_required", serde_json::json!({"permission_issue":issue}))),
        omy_remote::Error::FeishuPreflight(report) => Some(CmdError::with("feishu_app_check_required", serde_json::json!({"app_preflight":report}))),
        omy_remote::Error::FeishuOAuth(diagnostic) => Some(CmdError::with("feishu_oauth_failed", serde_json::json!({"oauth_diagnostic":diagnostic}))),
        _ => None,
    }
}
fn error(e: &omy_remote::Error) -> CmdError {
    if let Some(e) = permission_error(e) { return e; }
    let code = match e {
        omy_remote::Error::Unauthorized => "remote_unauthorized",
        omy_remote::Error::Forbidden => "remote_forbidden",
        omy_remote::Error::Uncertain(_) => "feishu_uncertain",
        omy_remote::Error::Unsupported("feishu_token_type") => "feishu_token_type",
        omy_remote::Error::Network(_) => "remote_network",
        _ => "feishu_failed",
    };
    CmdError::with(code,serde_json::json!({"detail":e.to_string()}))
}

fn login_error(e: &omy_remote::Error, stage: &'static str) -> CmdError {
    let diagnostic = omy_remote::feishu::auth::OAuthFailure::from_error(e, stage);
    // 只写固定分类与数值码，不记录 App ID、账号、授权 URL、scope 原文或任何响应正文。
    crate::applog::warn("feishu-auth", &diagnostic.to_string());
    let mut result = match e {
        omy_remote::Error::FeishuPermission(_) | omy_remote::Error::Uncertain(_) | omy_remote::Error::Unsupported(_) => error(e),
        _ => CmdError::with("feishu_oauth_failed", serde_json::json!({})),
    };
    if let Ok(value) = serde_json::to_value(diagnostic) && let Some(params) = result.params.as_object_mut() { params.insert("oauth_diagnostic".into(), value); }
    result
}

/// 只检查应用开通状态，不发设备授权。重复检查用短期句柄，不把 Secret 回填到 WebView。
#[tauri::command]
pub async fn feishu_app_check(login: tauri::State<'_,SharedLogin>, reg: tauri::State<'_,Arc<PlaceRegistry>>, mut request: LoginRequest) -> CmdResult<AppChecked> {
    let _start=login.start_gate.lock().await;
    let (app,root,label,writable,expected_account)=if let Some(handle)=&request.check_handle {
        let saved=login.checked.lock().map_err(|_|CmdError::code("feishu_failed"))?.remove(handle).filter(|c|c.expires>std::time::Instant::now()).ok_or_else(||CmdError::code("feishu_app_check_expired"))?;
        (saved.app.clone(),saved.root.clone(),saved.label.clone(),saved.writable,saved.expected_account.clone())
    } else if let Some(id)=&request.place_id {
        let place=reg.get(id).ok_or_else(||CmdError::code("remote_not_found"))?;
        let omy_remote::PlaceStore::Feishu(store)=place.store.as_ref() else {return Err(CmdError::code("feishu_failed"));};
        (store.session().ok_or_else(||CmdError::code("remote_unauthorized"))?.app_credentials().await.map_err(|e|error(&e))?,store.config().identity.root_folder.clone(),place.name.clone(),store.config().writable,Some(store.config().identity.account_id.clone()))
    } else {
        (AppCredentials::new(std::mem::take(&mut request.app_id),std::mem::take(&mut request.app_secret)).map_err(|e|error(&e))?,register::root_folder(&request.root_folder).map_err(|e|error(&e))?,std::mem::take(&mut request.name),request.writable,None)
    };
    // 在网络复查前作废旧通过结果；查询失败不能留下仍可授权的旧句柄。
    {let _commit=login.commit_gate.lock().await; login.cancel_all();}
    let oauth=OAuthClient::new().map_err(|e|error(&e))?;
    let report=oauth.preflight(&app,writable).await.map_err(|e|login_error(&e,"app_check"))?;
    let handle=omy_remote::virtuals::random_id();
    login.checked.lock().map_err(|_|CmdError::code("feishu_failed"))?.insert(handle.clone(),Arc::new(CheckedApp {app,root,label,writable,expected_account,report:report.clone(),expires:std::time::Instant::now()+std::time::Duration::from_secs(600)}));
    let expiry_handle=handle.clone();
    let shared=login.inner().clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(600)).await;
        if let Ok(mut entries)=shared.checked.lock() {entries.remove(&expiry_handle);}
    });
    Ok(AppChecked {handle,report})
}

/// 用户应用设备授权，不监听回调端口。
#[tauri::command]
pub async fn feishu_login_start(login: tauri::State<'_,SharedLogin>, reg: tauri::State<'_,Arc<PlaceRegistry>>, mut request: LoginRequest) -> CmdResult<LoginStarted> {
    let _start = login.start_gate.lock().await;
    let checked=if let Some(handle)=&request.check_handle {
        Some(login.checked.lock().map_err(|_|CmdError::code("feishu_failed"))?.get(handle).cloned().filter(|c|c.expires>std::time::Instant::now()).ok_or_else(||CmdError::code("feishu_app_check_expired"))?)
    } else {None};
    {
        let _commit = login.commit_gate.lock().await;
        login.cancel_all();
    }
    let (app, root, expected_account) = if let Some(saved)=&checked {
        request.name=saved.label.clone(); request.writable=saved.writable;
        (saved.app.clone(),saved.root.clone(),saved.expected_account.clone())
    } else if let Some(id) = &request.place_id {
        let place = reg.get(id).ok_or_else(|| CmdError::code("remote_not_found"))?;
        let omy_remote::PlaceStore::Feishu(store) = place.store.as_ref() else { return Err(CmdError::code("feishu_failed")); };
        request.name = place.name.clone();
        request.writable = store.config().writable;
        (store.session().ok_or_else(|| CmdError::code("remote_unauthorized"))?.app_credentials().await.map_err(|e| error(&e))?,
            store.config().identity.root_folder.clone(), Some(store.config().identity.account_id.clone()))
    } else {
        let root=register::root_folder(&request.root_folder).map_err(|e| error(&e))?;
        let app=AppCredentials::new(std::mem::take(&mut request.app_id),std::mem::take(&mut request.app_secret)).map_err(|e| error(&e))?;
        (app, root, None)
    };
    let oauth=OAuthClient::new().map_err(|e| error(&e))?;
    let preflight=if let Some(saved)=checked {saved.report.clone()} else {oauth.preflight(&app,request.writable).await.map_err(|e|login_error(&e,"app_check"))?};
    preflight.require_confirmation(request.app_permissions_checked).map_err(|e|error(&e))?;
    let device=oauth.begin_with_scope(&app,&preflight.oauth_scope()).await.map_err(|e| login_error(&omy_remote::feishu::auth::at_stage(e, "device_request"), "device_request"))?;
    let handle=omy_remote::virtuals::random_id();
    let prompt=device.prompt.clone();
    let mut pending=login.pending.lock().map_err(|_| CmdError::code("feishu_failed"))?;
    for old in pending.values() { old.cancel.cancel(); }
    pending.clear();
    pending.insert(handle.clone(),Arc::new(Pending { app,device,label:std::mem::take(&mut request.name),root,writable:request.writable,cancel:CancellationToken::new(),finishing:AtomicBool::new(false),expected_account }));
    Ok(LoginStarted {handle,prompt})
}

/// 开始后台轮询；命令等待完成，界面保持链接显示并可调用 cancel。
#[tauri::command]
pub async fn feishu_login_finish(login: tauri::State<'_,SharedLogin>, reg: tauri::State<'_,Arc<PlaceRegistry>>, handle: String) -> CmdResult<String> {
    let pending=login.pending.lock().map_err(|_| CmdError::code("feishu_failed"))?.get(&handle).cloned().ok_or_else(|| CmdError::code("feishu_failed"))?;
    if pending.finishing.swap(true,Ordering::SeqCst) { return Err(CmdError::code("feishu_failed")); }
    let result=async {
        let oauth=OAuthClient::new().map_err(|e| error(&e))?;
        let tokens=oauth.poll(&pending.app,&pending.device,&pending.cancel).await.map_err(|e| login_error(&omy_remote::feishu::auth::at_stage(e, "token_poll"), "token_poll"))?;
        omy_remote::feishu::permissions::require_login(&tokens, &pending.app.app_id, pending.writable).map_err(|e| login_error(&e, "token_poll"))?;
        let account=oauth.account(&tokens, &pending.app.app_id).await.map_err(|e| login_error(&e, "account"))?;
        if pending.expected_account.as_ref().is_some_and(|id| id != &account.account_id) { return Err(CmdError::code("feishu_account_mismatch")); }
        let _commit = login.commit_gate.lock().await;
        if pending.cancel.is_cancelled() { return Err(CmdError::code("feishu_failed")); }
        let config=register::config_path(None).map_err(|e| login_error(&e, "save"))?;
        let saved=register::save(&config,pending.app.clone(),account,tokens,&pending.label,&pending.root,pending.writable).await.map_err(|e| login_error(&e, "save"))?;
        let store=register::store(&saved,&config).map_err(|e| login_error(&e, "save"))?;
        reg.add_feishu_with_id(&saved,store).map_err(|e| login_error(&e, "save"))?;
        Ok(saved.id)
    }.await;
    if let Ok(mut entries)=login.pending.lock() { entries.remove(&handle); }
    result
}

/// 取消指定授权，不影响已保存位置。
#[tauri::command]
pub async fn feishu_login_cancel(login: tauri::State<'_,SharedLogin>, handle: String) -> CmdResult<()> {
    // 若授权已经进入原子提交，先等提交完成；返回后不会再有迟到的注册写入。
    let _commit = login.commit_gate.lock().await;
    if let Ok(mut checked)=login.checked.lock() {checked.remove(&handle);}
    if let Ok(mut pending)=login.pending.lock() && let Some(p)=pending.remove(&handle) { p.cancel.cancel(); }
    Ok(())
}

/// 已有位置只检查实际 token 和一页目录，不自动申请权限或创建测试文件。
#[tauri::command]
pub async fn feishu_permission_check(reg: tauri::State<'_,Arc<PlaceRegistry>>, place_id: String) -> CmdResult<omy_remote::feishu::permissions::PermissionReport> {
    let place = reg.get(&place_id).ok_or_else(|| CmdError::code("remote_not_found"))?;
    let omy_remote::PlaceStore::Feishu(store) = place.store.as_ref() else { return Err(CmdError::code("feishu_failed")); };
    store.permission_report().await.map_err(|e| error(&e))
}
/// 只按公开应用标识和受限 scope 重建官方地址，不能被用来启动任意 URL。
#[tauri::command]
pub async fn feishu_permission_open(login: tauri::State<'_,SharedLogin>, app_id: String, scopes: Vec<String>, writable: Option<bool>, check_handle: Option<String>) -> CmdResult<()> {
    // 有检查结果时直接用后端算好的链接：管理权限是否该带上取决于检查原因，
    // 前端再拼一遍就成了两处实现。
    if let Some(handle)=check_handle {
        let url=login.checked.lock().map_err(|_|CmdError::code("feishu_failed"))?.get(&handle).map(|c|c.report.permission_url.clone()).ok_or_else(||CmdError::code("feishu_app_check_expired"))?;
        return dispatch_link(url).await;
    }
    // 还没检查过：一键开通要连同读取权限清单的管理权限一起带上，否则首次检查必然查不到。
    let scopes=if scopes.is_empty() {omy_remote::feishu::permissions::setup_scopes(writable.unwrap_or(false))} else {scopes};
    let url = omy_remote::feishu::permissions::permission_url(&app_id, &scopes).map_err(|e| error(&e))?;
    dispatch_link(url).await
}
/// 只打开当前授权已校验的官方地址，不接受前端传入任意 URL。
#[tauri::command]
pub async fn feishu_authorization_open(login: tauri::State<'_,SharedLogin>, handle: String) -> CmdResult<()> {
    let url=login.pending.lock().map_err(|_| CmdError::code("feishu_failed"))?.get(&handle).map(|p|p.device.prompt.verification_uri.clone()).ok_or_else(|| CmdError::code("feishu_failed"))?;
    dispatch_link(url).await
}
async fn dispatch_link(url: String) -> CmdResult<()> {
    // 系统调度可能等待浏览器关联/DDE；不能在同步 IPC 上阻塞 WebView，让按钮看起来没反应。
    let result=tauri::async_runtime::spawn_blocking(move || open_authorization(&url)).await;
    let accepted=matches!(result,Ok(Ok(())));
    crate::applog::info("feishu-browser",if accepted {"官方页启动完成"} else {"官方页启动失败"});
    if accepted {Ok(())} else {Err(CmdError::code("feishu_open_failed"))}
}
fn official_url(url: &str) -> bool {
    // 原生打开接口也能启动文件/自定义协议，必须在 Rust 边界再次限制，不能只靠 UI。
    if url.len()>16384 || url.bytes().any(|b| b.is_ascii_control() || b==b'"') {return false;}
    let Ok(parsed)=url::Url::parse(url) else {return false;};
    parsed.scheme()=="https" && matches!(parsed.host_str(),Some("accounts.feishu.cn"|"open.feishu.cn"))
        && parsed.username().is_empty() && parsed.password().is_none() && parsed.port_or_known_default()==Some(443)
}
#[cfg(windows)]
fn open_authorization(url: &str) -> std::io::Result<()> {
    if !official_url(url) {return Err(std::io::Error::other("只支持飞书官方 HTTPS 页面"));}
    // 不解析/拼接默认浏览器命令；HTTPS 原文交给 ShellExecuteW，SW_SHOW 请求显示已有或新窗口。
    // open 而非 open_browser，避免 BROWSER 环境变量将官方页面交给任意命令。
    opener::open(url).map_err(|_| std::io::Error::other("系统未接受浏览器打开请求"))
}
#[cfg(target_os="macos")]
fn open_authorization(url: &str) -> std::io::Result<()> { open_with_command("open",url) }
#[cfg(all(unix,not(target_os="macos"),not(target_os="android")))]
fn open_authorization(url: &str) -> std::io::Result<()> { open_with_command("xdg-open",url) }
#[cfg(all(unix,not(target_os="android")))]
fn open_with_command(command: &str,url: &str) -> std::io::Result<()> {
    if !official_url(url) {return Err(std::io::Error::other("只支持飞书官方 HTTPS 页面"));}
    // 命令启动后也可能立即退出失败；后台阻塞任务中等待退出码，才能把打开失败传回界面。
    if std::process::Command::new(command).arg(url).status()?.success() {Ok(())}
    else {Err(std::io::Error::other("浏览器打开失败"))}
}
#[cfg(not(any(windows,target_os="macos",all(unix,not(target_os="android")))))]
fn open_authorization(url: &str) -> std::io::Result<()> {
    if !official_url(url) {return Err(std::io::Error::other("只支持飞书官方 HTTPS 页面"));}
    Err(std::io::Error::other("请复制授权链接到浏览器"))
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 不这样会怎样：原生启动接口成为任意文件/协议启动器，或改写长查询串。
    #[test]
    fn native_link_validation_rejects_files_commands_and_nonofficial_hosts() {
        assert!(official_url("https://accounts.feishu.cn/device?code=test%2Bvalue&scope=drive%3Adrive"),"官方设备URL必须保持完整查询串可用");
        assert!(official_url("https://open.feishu.cn/app/cli_test/auth?q=drive%3Adrive&op_from=openapi"),"权限页与授权页复用相同边界");
        for input in ["file:///E:/secret.txt","http://accounts.feishu.cn/device","https://accounts.feishu.cn.evil.test/device","https://user@accounts.feishu.cn/device","https://accounts.feishu.cn:8443/device","https://open.feishu.cn/\nfile","https://open.feishu.cn/\"arg","C:\\Windows\\explorer.exe","ms-settings:defaultapps"] {
            assert!(!official_url(input),"非官方/控制字符链接不能交给系统");
            assert!(open_authorization(input).is_err(),"拒绝必须发生在系统调用前，不能仅有验证函数而实际漏用");
        }
    }
    /// 不这样会怎样：共享 OAuth 数值码经 IPC 又退化成「没有权限」。
    #[test]
    fn oauth_diagnostic_survives_ipc_without_permission_recovery() {
        let source = omy_remote::Error::FeishuOAuth(Box::new(omy_remote::feishu::auth::OAuthFailure {stage:"token_poll",reason:"access_denied",code:24680,http_status:400}));
        let mapped = login_error(&source, "token_poll");
        assert_eq!(mapped.code,"feishu_oauth_failed","授权失败不应映射资源Forbidden");
        assert_eq!(mapped.params.pointer("/oauth_diagnostic/code").and_then(|v|v.as_i64()),Some(24680),"数值码必须到界面");
        assert_eq!(mapped.params.pointer("/oauth_diagnostic/stage").and_then(|v|v.as_str()),Some("token_poll"),"不能丢阶段");
        assert!(mapped.params.get("permission_issue").is_none(),"access_denied不能伪造申请scope的恢复链接");
    }

    /// 不这样会怎样：IPC吞掉共享恢复字段或把密码/令牌误串到错误参数。
    #[test]
    fn permission_recovery_is_preserved_in_ipc() {
        let issue = omy_remote::feishu::permissions::PermissionIssue::new(omy_remote::feishu::permissions::PermissionKind::ApplicationScope,"cli_test", &["drive:drive"]);
        let error = permission_error(&issue.clone().error()).expect("结构化映射");
        assert_eq!(error.code,"feishu_permission_required","错误码必须可被两端识别");
        assert_eq!(error.params.pointer("/permission_issue/permission_url").and_then(|v|v.as_str()),issue.permission_url.as_deref(),"链接不能在外壳丢失");
        assert!(error.params.pointer("/permission_issue/qr/modules").is_some(),"二维码必须到界面");
        assert!(permission_error(&omy_remote::Error::Forbidden).is_none(),"其它提供方拒绝不得伪造飞书提示");
    }
}
