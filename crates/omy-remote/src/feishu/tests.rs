//! 本地 TCP 假服务验证真实请求和加密存档，不使用用户飞书凭据。
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use omy_secret::{ProtectKey, Protector};
use super::auth::{Account, AppCredentials, OAuthClient, Tokens, now};
use super::session::{Identity, Session};
use crate::Error;

pub(super) struct Server {
    pub(super) base: String,
    pub(super) requests: Arc<Mutex<Vec<(tokio::time::Instant, String)>>>,
    job: tokio::task::JoinHandle<()>,
}
impl Drop for Server { fn drop(&mut self) { self.job.abort(); } }
impl Server {
    pub(super) async fn responses(bodies: Vec<String>) -> Self {
        Self::raw(bodies.into_iter().map(|b| format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{b}", b.len())).collect()).await
    }
    pub(super) async fn raw(responses: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("本地端口");
        let base = format!("http://{}", listener.local_addr().expect("地址"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let job = tokio::spawn(async move {
            for response in responses {
                let (mut socket, _) = listener.accept().await.expect("接收");
                let mut buf = Vec::new();
                while !buf.ends_with(b"\r\n\r\n") { buf.push(socket.read_u8().await.expect("头部")); }
                let head = String::from_utf8(buf.clone()).expect("请求");
                let len = head.lines().find_map(|l| l.split_once(':').filter(|(k,_)| k.eq_ignore_ascii_case("content-length")).and_then(|(_,v)| v.trim().parse::<usize>().ok())).unwrap_or(0);
                let mut body = vec![0; len];
                socket.read_exact(&mut body).await.expect("正文");
                buf.extend(body);
                captured.lock().expect("请求锁").push((tokio::time::Instant::now(), String::from_utf8(buf).expect("请求正文")));
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        Self { base, requests, job }
    }
}
fn app() -> AppCredentials { AppCredentials::new("cli_test".into(), "APP-SECRET-CANARY".into()).expect("凭据") }
fn issuance(access: &str, refresh: &str, kind: &str) -> String {
    serde_json::json!({"code":0,"access_token":access,"refresh_token":refresh,"expires_in":3600,"refresh_token_expires_in":86400,"scope":"drive:drive offline_access","token_type":kind}).to_string()
}
fn device() -> String {
    serde_json::json!({"device_code":"PRIVATE-DEVICE-CODE","user_code":"TEST-CODE","verification_uri":"https://accounts.feishu.cn/device","expires_in":40,"interval":1}).to_string()
}

/// 不这样会怎样：把租户身份scope误当用户scope、空应用放行，或查询失败继续设备授权。
#[tokio::test]
async fn app_preflight_distinguishes_missing_unavailable_and_user_identity() {
    use super::preflight::CheckState;
    let application_token=||serde_json::json!({"code":0,"access_token":"APP-TOKEN-CANARY","expires_in":3600,"token_type":"Bearer"}).to_string();
    for (scopes,state,reason) in [
        (serde_json::json!([]),CheckState::Missing,"work_scope_missing"),
        (serde_json::json!([{"scope":"drive:drive:readonly","token_types":["tenant"]}]),CheckState::Missing,"work_scope_missing"),
        (serde_json::json!([{"scope":"drive:drive:readonly"}]),CheckState::Unavailable,"identity_unclassified"),
        (serde_json::json!([{"scope":"drive:drive:readonly","token_types":["user"]}]),CheckState::Ready,"checked"),
    ] {
        let info=serde_json::json!({"code":0,"data":{"app":{"app_id":"cli_test","status":1,"scopes":scopes,"owner":{"name":"SECRET-CANARY"}}}}).to_string();
        let server=Server::responses(vec![application_token(),info]).await;
        let report=OAuthClient::testing(&server.base).preflight(&app(),false).await.expect("预检查");
        assert_eq!((report.state,report.reason),(state,reason),"查询失败或tenant scope不能当用户已授权");
        assert_eq!(report.require_confirmation(false).is_ok(),state==CheckState::Ready,"默认不得未经检查就授权");
        assert_eq!(report.require_confirmation(true).is_ok(),state!=CheckState::Missing,"已确认缺项即使声明核对也不能绕过");
        assert!(!serde_json::to_string(&report).expect("公开结果").contains("CANARY"),"应用token或owner不得进IPC");
        if state==CheckState::Ready {assert_eq!(report.oauth_scope(),"drive:drive:readonly","未开刷新权限不能偷偷带offline_access");}
        let requests=server.requests.lock().expect("捕获");
        assert_eq!(requests.len(),2,"预检查不能发设备授权或列云盘");
        assert!(requests[0].1.contains("grant_type=client_credentials") && !requests[0].1.contains("scope="),"应用凭据读取默认开通范围，不自动扩权");
        assert!(requests[1].1.starts_with("GET /open-apis/application/v6/applications/me?") && requests[1].1.contains("lang=zh_cn"),"只能读自身应用信息");
    }
    let server=Server::responses(vec![application_token(),serde_json::json!({"code":99991672,"msg":"SECRET-CANARY"}).to_string()]).await;
    let report=OAuthClient::testing(&server.base).preflight(&app(),true).await.expect("管理权限不足");
    assert_eq!((report.state,report.reason,report.code),(CheckState::Unavailable,"management_scope_required",99991672),"管理查询缺权限不等于云盘权限为空");
    assert!(report.issue.is_none(),"未知状态不能凭空伪造云盘缺项");
    assert!(report.require_confirmation(false).is_err(),"自动检测不可用不能当通过");
}

/// 不这样会怎样：未知启用状态请求错误scope，离线权限丢失后仍扩权，异常响应泄露秘密。
#[tokio::test]
async fn app_preflight_checks_status_refresh_and_invalid_responses() {
    use super::preflight::CheckState;
    let token=||serde_json::json!({"code":0,"access_token":"APP-TOKEN-CANARY","expires_in":3600,"token_type":"Bearer"}).to_string();
    for (status,state,scope) in [(0,CheckState::Missing,"drive:drive"),(2,CheckState::Missing,"drive:drive"),(3,CheckState::Unavailable,"drive:drive"),(1,CheckState::Ready,"drive:drive offline_access")] {
        let info=serde_json::json!({"code":0,"data":{"app":{"app_id":"cli_test","status":status,"scopes":[{"scope":"drive:drive","token_types":["user","tenant"]},{"scope":"offline_access","token_types":["user"]}]}}}).to_string();
        let server=Server::responses(vec![token(),info]).await;
        let report=OAuthClient::testing(&server.base).preflight(&app(),false).await.expect("应用状态");
        assert_eq!(report.state,state,"未知或未启用应用不能假装检查通过");
        assert_eq!(report.oauth_scope(),scope,"只读已开全读写时可复用，但状态未知不得附加刷新权限");
    }
    for types in [serde_json::json!([]),serde_json::json!(["unknown"]),serde_json::json!([1])] {
        let info=serde_json::json!({"code":0,"data":{"app":{"app_id":"cli_test","status":1,"scopes":[{"scope":"drive:drive:readonly","token_types":types}]}}}).to_string();
        let server=Server::responses(vec![token(),info]).await;
        let report=OAuthClient::testing(&server.base).preflight(&app(),false).await.expect("身份分类");
        assert_eq!(report.reason,"identity_unclassified","未知身份字段不能误判为明确缺项");
    }
    let missing=serde_json::json!({"code":0,"data":{"app":{"app_id":"cli_test","status":1}}}).to_string();
    let server=Server::responses(vec![token(),missing]).await;
    assert_eq!(OAuthClient::testing(&server.base).preflight(&app(),false).await.expect("无清单").state,CheckState::Unavailable,"无清单不能当空清单");
    let wrong=serde_json::json!({"code":0,"data":{"app":{"app_id":"OTHER-CANARY","status":1,"scopes":[]}}}).to_string();
    let server=Server::responses(vec![token(),wrong]).await;
    let error=OAuthClient::testing(&server.base).preflight(&app(),false).await.expect_err("身份不匹配");
    assert!(!error.to_string().contains("CANARY"),"跨应用响应不应回显任何数据");
    let server=Server::responses(vec![serde_json::json!({"error":"invalid_client","code":20002,"error_description":"SECRET-CANARY"}).to_string()]).await;
    let Error::FeishuOAuth(error)=OAuthClient::testing(&server.base).preflight(&app(),false).await.expect_err("凭据错误") else {panic!("安全诊断");};
    assert_eq!((error.stage,error.reason,error.code),("app_check","invalid_client",20002),"应用凭据失败必须发生在预检查，不伪装设备拒绝");
    assert!(!error.to_string().contains("CANARY"),"原始响应不能泄露");
}

/// 不这样会怎样：设备首步缺权限只报笼统授权失败，HTTP错误自由正文泄露秘密。
#[tokio::test]
async fn invalid_scope_has_application_recovery_and_read_request_is_minimal() {
    let body = serde_json::json!({"error":"invalid_scope","error_description":"APP-SECRET-CANARY","code":20027}).to_string();
    let server = Server::raw(vec![format!("HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len())]).await;
    let Error::FeishuPermission(issue) = OAuthClient::testing(&server.base).begin(&app(),false).await.err().expect("缺scope") else { panic!("需要恢复信息"); };
    assert_eq!(issue.kind, super::permissions::PermissionKind::ApplicationScope, "明确invalid_scope需要开通入口");
    let diagnostic = issue.oauth_diagnostic.as_ref().expect("授权阶段");
    assert_eq!((diagnostic.stage,diagnostic.code,diagnostic.http_status),("device_request",20027,400),"有恢复入口仍必须保留真实授权响应码");
    assert!(!issue.to_string().contains("CANARY"), "不得回显自由正文");
    let request = &server.requests.lock().expect("请求")[0].1;
    assert!(!request.contains("metadata") && request.contains("drive%3Adrive%3Areadonly"), "当前接口不需元数据权限不能额外申请");
}

/// 不这样会怎样：设备秘密经 IPC 输出，或者错误地加回调/租户 token，授权就不是用户应用流程。
#[tokio::test]
async fn device_authorization_emits_only_public_prompt_and_polls_form() {
    let server = Server::responses(vec![device(), "{\"error\":\"authorization_pending\"}".into(), issuance("ACCESS-CANARY", "REFRESH-CANARY", "Bearer")]).await;
    let oauth = OAuthClient::testing(&server.base);
    let device = oauth.begin(&app(), true).await.expect("设备授权");
    let prompt = serde_json::to_string(&device.prompt).expect("公开提示");
    assert!(!prompt.contains("PRIVATE-DEVICE-CODE") && !prompt.contains("APP-SECRET"), "秘密不能到界面");
    let tokens = oauth.poll(&app(), &device, &CancellationToken::new()).await.expect("轮询");
    assert_eq!(tokens.access_token, "ACCESS-CANARY", "pending 不能提前当完成");
    let requests = server.requests.lock().expect("捕获");
    assert!(requests[0].1.starts_with("POST /oauth/v1/device_authorization") && requests[0].1.to_lowercase().contains("authorization: basic "), "首步必须用用户应用的 Basic 认证");
    assert!(requests[1].1.contains("client_secret=APP-SECRET-CANARY") && requests[1].1.starts_with("POST /oauth/v3/token"), "轮询必须用 v3 表单");
    assert!(requests.iter().all(|(_,r)| !r.contains("redirect_uri") && !r.contains("callback")), "不能暗中要求回调服务器");
}

/// 不这样会怎样：被要求减速还继续固定频率轮询，或者用户取消后继续授权。
#[tokio::test]
async fn slow_down_increases_interval_and_cancel_stops_polling() {
    let server = Server::responses(vec![device(), "{\"error\":\"slow_down\"}".into(), issuance("A", "R", "Bearer")]).await;
    let oauth = OAuthClient::testing(&server.base);
    let device = oauth.begin(&app(), false).await.expect("授权");
    oauth.poll(&app(), &device, &CancellationToken::new()).await.expect("减速后完成");
    {
        let captured = server.requests.lock().expect("捕获");
        assert!(captured[2].0.duration_since(captured[1].0) >= Duration::from_secs(6), "slow_down 必须在原 interval 上增加五秒");
    }
    let server = Server::responses(vec![self::device()]).await;
    let oauth = OAuthClient::testing(&server.base);
    let device = oauth.begin(&app(), false).await.expect("授权");
    let cancel = CancellationToken::new(); cancel.cancel();
    assert!(oauth.poll(&app(), &device, &cancel).await.is_err(), "取消必须停止");
    assert_eq!(server.requests.lock().expect("请求").len(), 1, "取消之后不能还发 token 请求");
}

/// 不这样会怎样：拒绝/过期继续重试，或 DPoP 令牌被当成 Bearer 暴露给 API。
#[tokio::test]
async fn denial_expiry_and_dpop_are_terminal() {
    for error in ["access_denied", "expired_token", "invalid_grant"] {
        let server = Server::responses(vec![device(), serde_json::json!({"error":error}).to_string()]).await;
        let oauth = OAuthClient::testing(&server.base);
        let device = oauth.begin(&app(), true).await.expect("授权");
        assert!(oauth.poll(&app(), &device, &CancellationToken::new()).await.is_err(), "终态不能当 pending");
        assert_eq!(server.requests.lock().expect("请求").len(), 2, "失败之后不能再轮询");
    }
    let server = Server::responses(vec![device(), issuance("A", "R", "DPoP")]).await;
    let oauth = OAuthClient::testing(&server.base);
    let device = oauth.begin(&app(), true).await.expect("授权");
    assert!(matches!(oauth.poll(&app(), &device, &CancellationToken::new()).await, Err(Error::Unsupported("feishu_token_type"))), "没有证明密钥不能接受 DPoP");
}

/// 不这样会怎样：拒绝被折叠成「没有权限」，未知正文泄密，HTTP 失败状态或数值码丢失。
#[tokio::test]
async fn oauth_failure_keeps_stage_code_and_redacts_unknown_reason() {
    for (reason, expected) in [("access_denied", "access_denied"), ("APP-SECRET-CANARY", "other")] {
        let body = serde_json::json!({"error":reason,"error_description":"REFRESH-CANARY","code":24680}).to_string();
        let raw = format!("HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
        let server = Server::raw(vec![format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", self::device().len(), self::device()), raw]).await;
        let oauth = OAuthClient::testing(&server.base);
        let device = oauth.begin(&app(),false).await.expect("授权");
        let error = oauth.poll(&app(), &device, &CancellationToken::new()).await.err().expect("拒绝");
        let Error::FeishuOAuth(diagnostic) = &error else { panic!("必须是授权失败，不是资源权限：{error}"); };
        assert_eq!((diagnostic.stage, diagnostic.reason, diagnostic.code, diagnostic.http_status), ("token_poll", expected, 24680, 400), "失败阶段与数值码必须保留，未知原因必须裁剪");
        assert!(!serde_json::to_string(diagnostic).expect("公开诊断").contains("CANARY") && !error.to_string().contains("CANARY"), "任何自由正文不能进入诊断");
        assert!(!error.is_retryable(), "授权终态不能通用重试");
        assert_eq!(server.requests.lock().expect("捕获").len(), 2, "拒绝后不能轮询或读取账号/云盘");
    }
    let server = Server::responses(vec![serde_json::json!({"code":20010,"error":"access_denied"}).to_string()]).await;
    let Error::FeishuOAuth(diagnostic) = OAuthClient::testing(&server.base).begin(&app(),false).await.err().expect("设备首步失败") else { panic!("首步诊断"); };
    assert_eq!((diagnostic.stage, diagnostic.code), ("device_request", 20010), "首步失败不能标成获取令牌失败");
}

/// 不这样会怎样：user_info 的 403 被误归成文件夹权限、用户被诱导加通讯录 scope。
#[tokio::test]
async fn identity_denial_is_not_drive_resource_denial() {
    let body = serde_json::json!({"code":20010,"msg":"APP-SECRET-CANARY"}).to_string();
    let server = Server::raw(vec![format!("HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len())]).await;
    let tokens = Tokens {access_token:"ACCESS-CANARY".into(),refresh_token:None,expires_at:now()+300,refresh_expires_at:None,scope:"drive:drive:readonly".into()};
    let Error::FeishuOAuth(diagnostic) = OAuthClient::testing(&server.base).account(&tokens,"cli_test").await.expect_err("身份拒绝") else { panic!("不能伪装为云盘权限"); };
    assert_eq!((diagnostic.stage,diagnostic.http_status,diagnostic.code),("account",403,20010), "身份阶段与响应代码必须可辨");
    assert!(!diagnostic.to_string().contains("CANARY"), "不能回传接口自由 msg");
    let requests = server.requests.lock().expect("请求");
    assert_eq!(requests.len(),1,"失败不能试探通讯录或云盘");
    assert!(requests[0].1.starts_with("GET /open-apis/authen/v1/user_info"), "身份仅用官方无需敏感字段权限的接口");
}

#[derive(Default)]
pub(super) struct MemoryProtector(Mutex<HashMap<String, ProtectKey>>);
impl Protector for MemoryProtector {
    fn name(&self) -> &'static str { "test" }
    fn retrieve(&self, id: &str) -> omy_secret::Result<ProtectKey> { self.0.lock().expect("后端").get(id).cloned().ok_or(omy_secret::Error::NotFound) }
    fn store(&self, id: &str, key: &ProtectKey) -> omy_secret::Result<()> { self.0.lock().expect("后端").insert(id.into(), key.clone()); Ok(()) }
    fn delete(&self, id: &str) -> omy_secret::Result<()> { self.0.lock().expect("后端").remove(id); Ok(()) }
}
pub(super) struct Temp(pub(super) std::path::PathBuf);
impl Temp { pub(super) fn new() -> Self { let p = std::env::temp_dir().join(format!("omy-fs-{}", crate::virtuals::random_id())); std::fs::create_dir_all(&p).expect("临时目录"); Self(p) } }
impl Drop for Temp { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
fn identity() -> Identity { Identity { app_id:"cli_test".into(), account_id:"account-test".into(), root_folder:"folder-test".into() } }
fn expired() -> Tokens { Tokens { access_token:"OLD-ACCESS-CANARY".into(), refresh_token:Some("OLD-REFRESH-CANARY".into()), expires_at:now().saturating_sub(1), refresh_expires_at:Some(now()+86400), scope:"drive:drive offline_access".into() } }

/// 不这样会怎样：GUI/CLI 各消费一次同一 refresh_token，或新 token 成功后未原子落盘而丢失。
#[tokio::test]
async fn session_refresh_is_serialized_and_encrypted() {
    let temp = Temp::new();
    let server = Server::responses(vec![issuance("NEW-ACCESS-CANARY", "NEW-REFRESH-CANARY", "Bearer")]).await;
    let protector = Arc::new(MemoryProtector::default());
    let path = Session::path(&temp.0.join("config.toml"), "p1").expect("路径");
    let a = Session::new(path.clone(), identity(), protector.clone(), OAuthClient::testing(&server.base));
    a.save_authorized(app(), Account { account_id:"account-test".into(), name:"测试".into() }, expired()).await.expect("保存");
    let b = Session::new(path.clone(), identity(), protector.clone(), OAuthClient::testing(&server.base));
    let (first, second) = tokio::join!(a.tokens(), b.tokens());
    assert_eq!(first.expect("第一端").access_token, "NEW-ACCESS-CANARY", "新令牌必须可用");
    assert_eq!(second.expect("第二端").refresh_token.as_deref(), Some("NEW-REFRESH-CANARY"), "第二端必须重读存档不再刷新旧令牌");
    {
        let requests = server.requests.lock().expect("请求");
        assert_eq!(requests.len(), 1, "两端只能进行一次刷新");
        assert!(requests[0].1.contains("grant_type=refresh_token") && !requests[0].1.to_lowercase().contains("authorization: basic"), "v3 刷新不得混用两种认证");
    }
    let disk = std::fs::read_to_string(&path).expect("存档");
    assert!(!disk.contains("CANARY") && !disk.contains("测试") && !disk.contains("account-test"), "磁盘必须只存加密信封");
    let different = Session::new(path.clone(), Identity { root_folder:"other".into(), ..identity() }, protector.clone(), OAuthClient::testing(&server.base));
    assert!(matches!(different.tokens().await, Err(Error::Conflict)), "根目录/应用/账号不同不能串用登录态");
    let reauth = b.app_credentials().await.expect("重新授权凭据");
    assert_eq!(reauth.app_id,"cli_test", "重授权凭据必须来自当前加密存档");
    assert_eq!(reauth.app_secret,"APP-SECRET-CANARY", "不能要求用户把秘密回传到前端");
    protector.0.lock().expect("后端").clear();
    assert!(matches!(b.tokens().await, Err(Error::Unauthorized)), "保护密钥丢失必须重新授权不能静默建新密钥");
    assert_eq!(std::fs::read_to_string(path).expect("存档"), disk, "读取失败不得改旧存档");
}

/// 不这样会怎样：响应丢失后下一进程重放已消费凭据，永远无法恢复且反复打请求。
#[tokio::test]
async fn uncertain_refresh_is_persisted_and_never_replayed() {
    let temp = Temp::new();
    let server = Server::raw(vec!["HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{".into()]).await;
    let protector = Arc::new(MemoryProtector::default());
    let path = Session::path(&temp.0.join("config.toml"), "p1").expect("路径");
    let session = Session::new(path.clone(), identity(), protector.clone(), OAuthClient::testing(&server.base));
    session.save_authorized(app(), Account { account_id:"account-test".into(), name:"测试".into() }, expired()).await.expect("保存");
    assert!(matches!(session.tokens().await, Err(Error::Uncertain(_))), "截断响应要标记不确定");
    let resumed = Session::new(path, identity(), protector, OAuthClient::testing(&server.base));
    assert!(matches!(resumed.tokens().await, Err(Error::Uncertain(_))), "下一进程必须读到 pending");
    assert_eq!(server.requests.lock().expect("请求").len(), 1, "不得重放旧 refresh_token");
}

/// 不这样会怎样：接口返回回显秘密的错误正文，秘密就会写进日志或展示给用户。
#[tokio::test]
async fn oauth_errors_are_redacted_and_missing_refresh_is_supported() {
    let server = Server::responses(vec![serde_json::json!({"error":"invalid_client","error_description":"APP-SECRET-CANARY","code":20002}).to_string()]).await;
    let error = OAuthClient::testing(&server.base).begin(&app(), true).await.err().expect("错误");
    assert!(!error.to_string().contains("CANARY"), "错误不能回显服务端正文");
    let server = Server::responses(vec![device(), serde_json::json!({"access_token":"A","expires_in":300,"token_type":"Bearer","scope":"drive:drive:readonly"}).to_string()]).await;
    let oauth = OAuthClient::testing(&server.base);
    let device = oauth.begin(&app(), false).await.expect("授权");
    let tokens = oauth.poll(&app(), &device, &CancellationToken::new()).await.expect("无 refresh_token");
    assert!(tokens.refresh_token.is_none() && tokens.usable(), "无 offline_access 仍能在有效期使用");
    assert!(matches!(oauth.refresh(&app(), &tokens).await, Err(Error::Unauthorized)), "到期必须重新授权不编造刷新凭据");
}
