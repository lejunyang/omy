//! 飞书设备授权 IPC：界面只拿官方链接/验证码和流程句柄，不拿令牌或 App Secret。
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio_util::sync::CancellationToken;
use zeroize::{Zeroize, ZeroizeOnDrop};
use omy_remote::feishu::{auth::{AppCredentials, DeviceAuthorization, DevicePrompt, OAuthClient}, register};
use crate::commands::{CmdError, CmdResult};
use crate::places::PlaceRegistry;

struct Pending {
    app: AppCredentials,
    device: DeviceAuthorization,
    label: String,
    root: String,
    writable: bool,
    cancel: CancellationToken,
    finishing: AtomicBool,
}
/// 一次只能存在一条飞书授权，防重复点击创建多条待授权凭据。
#[derive(Default)]
pub struct LoginState {
    pending: Mutex<HashMap<String,Arc<Pending>>>,
    start_gate: tokio::sync::Mutex<()>,
    commit_gate: tokio::sync::Mutex<()>,
}
impl LoginState {
    fn cancel_all(&self) {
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
}
/// 授权开始返回的公开信息。
#[derive(serde::Serialize)]
pub struct LoginStarted { handle: String, prompt: DevicePrompt }
fn error(e: &omy_remote::Error) -> CmdError {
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

/// 用户应用设备授权，不监听回调端口。
#[tauri::command]
pub async fn feishu_login_start(login: tauri::State<'_,SharedLogin>, mut request: LoginRequest) -> CmdResult<LoginStarted> {
    let _start = login.start_gate.lock().await;
    {
        let _commit = login.commit_gate.lock().await;
        login.cancel_all();
    }
    let root=register::root_folder(&request.root_folder).map_err(|e| error(&e))?;
    let app=AppCredentials::new(std::mem::take(&mut request.app_id),std::mem::take(&mut request.app_secret)).map_err(|e| error(&e))?;
    let oauth=OAuthClient::new().map_err(|e| error(&e))?;
    let device=oauth.begin(&app,request.writable).await.map_err(|e| error(&e))?;
    let handle=omy_remote::virtuals::random_id();
    let prompt=device.prompt.clone();
    let mut pending=login.pending.lock().map_err(|_| CmdError::code("feishu_failed"))?;
    for old in pending.values() { old.cancel.cancel(); }
    pending.clear();
    pending.insert(handle.clone(),Arc::new(Pending { app,device,label:std::mem::take(&mut request.name),root,writable:request.writable,cancel:CancellationToken::new(),finishing:AtomicBool::new(false) }));
    Ok(LoginStarted {handle,prompt})
}

/// 开始后台轮询；命令等待完成，界面保持链接显示并可调用 cancel。
#[tauri::command]
pub async fn feishu_login_finish(login: tauri::State<'_,SharedLogin>, reg: tauri::State<'_,Arc<PlaceRegistry>>, handle: String) -> CmdResult<String> {
    let pending=login.pending.lock().map_err(|_| CmdError::code("feishu_failed"))?.get(&handle).cloned().ok_or_else(|| CmdError::code("feishu_failed"))?;
    if pending.finishing.swap(true,Ordering::SeqCst) { return Err(CmdError::code("feishu_failed")); }
    let result=async {
        let oauth=OAuthClient::new().map_err(|e| error(&e))?;
        let tokens=oauth.poll(&pending.app,&pending.device,&pending.cancel).await.map_err(|e| error(&e))?;
        if pending.writable && !tokens.has_scope("drive:drive") { return Err(CmdError::code("feishu_write_scope")); }
        let account=oauth.account(&tokens).await.map_err(|e| error(&e))?;
        let _commit = login.commit_gate.lock().await;
        if pending.cancel.is_cancelled() { return Err(CmdError::code("feishu_failed")); }
        let config=register::config_path(None).map_err(|e| error(&e))?;
        let saved=register::save(&config,pending.app.clone(),account,tokens,&pending.label,&pending.root,pending.writable).await.map_err(|e| error(&e))?;
        let store=register::store(&saved,&config).map_err(|e| error(&e))?;
        reg.add_feishu_with_id(&saved,store).map_err(|e| error(&e))?;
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
    if let Ok(mut pending)=login.pending.lock() && let Some(p)=pending.remove(&handle) { p.cancel.cancel(); }
    Ok(())
}

/// 只打开当前授权已校验的官方地址，不接受前端传入任意 URL。
#[tauri::command]
pub fn feishu_authorization_open(login: tauri::State<'_,SharedLogin>, handle: String) -> CmdResult<()> {
    let pending=login.pending.lock().map_err(|_| CmdError::code("feishu_failed"))?.get(&handle).cloned().ok_or_else(|| CmdError::code("feishu_failed"))?;
    open_authorization(&pending.device.prompt.verification_uri).map_err(|_| CmdError::code("feishu_open_failed"))
}
#[cfg(windows)]
fn open_authorization(url: &str) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("explorer.exe").arg(url).creation_flags(0x0800_0000).spawn().map(|_| ())
}
#[cfg(target_os="macos")]
fn open_authorization(url: &str) -> std::io::Result<()> { std::process::Command::new("open").arg(url).spawn().map(|_| ()) }
#[cfg(all(unix,not(target_os="macos"),not(target_os="android")))]
fn open_authorization(url: &str) -> std::io::Result<()> { std::process::Command::new("xdg-open").arg(url).spawn().map(|_| ()) }
#[cfg(not(any(windows,target_os="macos",all(unix,not(target_os="android")))))]
fn open_authorization(_url: &str) -> std::io::Result<()> { Err(std::io::Error::other("请复制授权链接到浏览器")) }
