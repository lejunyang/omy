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
        (serde_json::json!([{"scope":"space:document:retrieve","token_types":["tenant"]},{"scope":"drive:file:download","token_types":["tenant"]}]),CheckState::Missing,"work_scope_missing"),
        (serde_json::json!([{"scope":"space:document:retrieve"}]),CheckState::Unavailable,"identity_unclassified"),
        (serde_json::json!([{"scope":"space:document:retrieve","token_types":["user"]},{"scope":"drive:file:download","token_types":["user"]}]),CheckState::Ready,"checked"),
        (serde_json::json!([{"scope":"drive:drive","token_types":["user"]}]),CheckState::Missing,"work_scope_missing"),
    ] {
        let info=serde_json::json!({"code":0,"data":{"app":{"app_id":"cli_test","status":1,"scopes":scopes,"owner":{"name":"SECRET-CANARY"}}}}).to_string();
        let server=Server::responses(vec![application_token(),info]).await;
        let report=OAuthClient::testing(&server.base).preflight(&app(),false).await.expect("预检查");
        assert_eq!((report.state,report.reason),(state,reason),"查询失败或tenant scope不能当用户已授权");
        assert!(report.require_confirmation(false).is_ok(),"已知缺scope仍可由设备授权页自动开通");
        assert!(report.require_confirmation(true).is_ok(),"人工标记不影响飞书页面实际开通流程");
        assert!(!serde_json::to_string(&report).expect("公开结果").contains("CANARY"),"应用token或owner不得进IPC");
        if state==CheckState::Ready {assert_eq!(report.oauth_scope(),"space:document:retrieve drive:file:download","未开刷新权限不能偷偷带offline_access");}
        let requests=server.requests.lock().expect("捕获");
        assert_eq!(requests.len(),2,"预检查不能发设备授权或列云盘");
        assert!(requests[0].1.contains("grant_type=client_credentials") && !requests[0].1.contains("scope="),"应用凭据读取默认开通范围，不自动扩权");
        assert!(requests[1].1.starts_with("GET /open-apis/application/v6/applications/me?") && requests[1].1.contains("lang=zh_cn"),"只能读自身应用信息");
    }
    let server=Server::responses(vec![application_token(),serde_json::json!({"code":99991672,"msg":"SECRET-CANARY"}).to_string()]).await;
    let report=OAuthClient::testing(&server.base).preflight(&app(),true).await.expect("管理权限不足");
    assert_eq!((report.state,report.reason,report.code),(CheckState::Unavailable,"management_scope_required",99991672),"管理查询缺权限不等于云盘权限为空");
    assert!(report.issue.is_none(),"未知状态不能凭空伪造云盘缺项");
    assert!(report.require_confirmation(false).is_ok(),"管理清单查询受限时仍允许显式生成工作scope链接");
}

/// 不这样会怎样：未知启用状态请求错误scope，离线权限丢失后仍扩权，异常响应泄露秘密。
#[tokio::test]
async fn app_preflight_checks_status_refresh_and_invalid_responses() {
    use super::preflight::CheckState;
    let token=||serde_json::json!({"code":0,"access_token":"APP-TOKEN-CANARY","expires_in":3600,"token_type":"Bearer"}).to_string();
    for (status,state) in [(0,CheckState::Missing),(2,CheckState::Missing),(3,CheckState::Unavailable),(1,CheckState::Ready)] {
        let info=serde_json::json!({"code":0,"data":{"app":{"app_id":"cli_test","status":status,"scopes":[{"scope":"space:document:retrieve","token_types":["user","tenant"]},{"scope":"drive:file:download","token_types":["user"]},{"scope":"offline_access","token_types":["user"]}]}}}).to_string();
        let server=Server::responses(vec![token(),info]).await;
        let report=OAuthClient::testing(&server.base).preflight(&app(),false).await.expect("应用状态");
        assert_eq!(report.state,state,"未知或未启用应用不能假装检查通过");
        assert_eq!(report.require_confirmation(false).is_ok(),!matches!(status,0|2),"停用状态必须阻断，不能被可申请scope覆盖");
        assert_eq!(report.oauth_scope(),if matches!(status,0|2) {"space:document:retrieve drive:file:download"} else {"space:document:retrieve drive:file:download offline_access"},"只请求细分工作范围，刷新仅随已确认权限附加");
    }
    for types in [serde_json::json!([]),serde_json::json!(["unknown"]),serde_json::json!([1])] {
        let info=serde_json::json!({"code":0,"data":{"app":{"app_id":"cli_test","status":1,"scopes":[{"scope":"space:document:retrieve","token_types":types}]}}}).to_string();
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

/// 不这样会怎样：真实21001在清单查询前终止，或者兼容处理重放用户授权/秘密泄露。
#[tokio::test]
async fn app_check_21001_uses_scope_free_legacy_credential_only() {
    let denied=serde_json::json!({"code":21001,"error":"invalid_scope","error_description":"APP-SECRET-CANARY"}).to_string();
    let legacy=serde_json::json!({"code":0,"tenant_access_token":"LEGACY-TOKEN-CANARY","expire":7200}).to_string();
    let info=serde_json::json!({"code":99991672,"msg":"OWNER-CANARY"}).to_string();
    let raw=|status:&str,body:String| format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}",body.len());
    let server=Server::raw(vec![raw("400 Bad Request",denied),raw("200 OK",legacy),raw("200 OK",info)]).await;
    let report=OAuthClient::testing(&server.base).preflight(&app(),false).await.expect("兼容后返回权限入口");
    assert_eq!(report.reason,"management_scope_required","凭据兼容后缺清单查询权限需要可操作结果");
    // 查不到清单的根因就是缺管理权限：链接不带它，用户开通完工作权限后检查仍然停在这里
    assert!(report.permission_url.contains("q=application%3Aapplication%3Aself_manage%2Cspace%3Adocument%3Aretrieve%2Cdrive%3Afile%3Adownload"),"入口必须带管理权限与所选工作权限");
    assert!(report.require_confirmation(false).is_ok(),"用户主动生成工作scope链接不应再被人工声明阻挡");
    assert!(!serde_json::to_string(&report).expect("报告").contains("CANARY"),"旧token与错误正文均不得返回前端");
    let requests=server.requests.lock().expect("请求");
    assert_eq!(requests.len(),3,"兼容最多一次且只能查询本应用，不发用户授权或读云盘");
    assert!(requests[1].1.starts_with("POST /open-apis/auth/v3/tenant_access_token/internal"),"21001必须走已公开支持的应用凭据接口");
    let (_,body)=requests[1].1.split_once("\r\n\r\n").expect("正文");
    let payload:serde_json::Value=serde_json::from_str(body).expect("JSON");
    assert_eq!(payload.get("app_id").and_then(|v|v.as_str()),Some("cli_test"),"不能借用宿主应用");
    assert!(payload.get("scope").is_none(),"旧兼容不得申请未知scope");
    assert!(requests[2].1.contains("Bearer LEGACY-TOKEN-CANARY"),"后续仅以此应用的临时凭据查自身");
}

/// 不这样会怎样：21001 换成 HTTP 200 且不带 error 字段时（真实出现过）不走兼容，用户在第一步就失败。
#[tokio::test]
async fn app_check_21001_with_http_200_still_uses_legacy_credential() {
    let raw=|status:&str,body:String| format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}",body.len());
    let denied=serde_json::json!({"code":21001,"msg":"APP-SECRET-CANARY"}).to_string();
    let legacy=serde_json::json!({"code":0,"tenant_access_token":"LEGACY-TOKEN-CANARY","expire":7200}).to_string();
    let info=serde_json::json!({"code":0,"data":{"app":{"app_id":"cli_test","status":1,"scopes":[{"scope":"space:document:retrieve","token_types":["user"]},{"scope":"drive:file:download","token_types":["user"]}]}}}).to_string();
    let server=Server::raw(vec![raw("200 OK",denied),raw("200 OK",legacy),raw("200 OK",info)]).await;
    let report=OAuthClient::testing(&server.base).preflight(&app(),false).await.expect("HTTP 200 的 21001 也要兼容");
    assert_eq!(report.state,super::preflight::CheckState::Ready);
    let requests=server.requests.lock().expect("请求");
    assert!(requests[1].1.starts_with("POST /open-apis/auth/v3/tenant_access_token/internal"),"必须换到旧应用凭据接口");
}

/// 不这样会怎样：清单接口回一个没见过的错误码，整个接入在第一步硬失败，用户连「仍然授权」都点不到。
#[tokio::test]
async fn unknown_app_info_error_is_unavailable_not_fatal() {
    use super::preflight::CheckState;
    let raw=|status:&str,body:String| format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}",body.len());
    let token=serde_json::json!({"code":0,"access_token":"APP-TOKEN-CANARY","expires_in":3600,"token_type":"Bearer"}).to_string();
    let rejected=serde_json::json!({"code":21001,"msg":"OWNER-CANARY"}).to_string();
    let server=Server::raw(vec![raw("200 OK",token.clone()),raw("200 OK",rejected)]).await;
    let report=OAuthClient::testing(&server.base).preflight(&app(),false).await.expect("读不到清单不是硬失败");
    assert_eq!((report.state,report.reason,report.code),(CheckState::Unavailable,"app_info_rejected",21001),"要保留数值码供排查");
    assert!(report.require_confirmation(false).is_ok(),"读不到清单仍须允许用户授权");
    assert!(!serde_json::to_string(&report).expect("报告").contains("CANARY"),"错误正文不能进前端");
    let server=Server::raw(vec![raw("200 OK",token),raw("503 Service Unavailable",serde_json::json!({"code":1}).to_string())]).await;
    assert!(OAuthClient::testing(&server.base).preflight(&app(),false).await.is_err(),"服务端故障要报错让用户重试，不能当成检查完成");
}

/// 不这样会怎样：新旧两个应用凭据接口都回 21001（平台策略拒绝，真实复现）时归成 other，
/// 用户只看到「按错误码排查」，去反复开通权限、发布版本，而这根本不是应用配置问题。
#[tokio::test]
async fn app_check_21001_on_both_endpoints_is_platform_policy() {
    let raw=|status:&str,body:String| format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}",body.len());
    let blocked=serde_json::json!({"code":21001,"msg":"Access denied by access control policy. POLICY-CANARY"}).to_string();
    let server=Server::raw(vec![raw("200 OK",blocked.clone()),raw("200 OK",blocked)]).await;
    let Error::FeishuOAuth(error)=OAuthClient::testing(&server.base).preflight(&app(),false).await.expect_err("策略拒绝") else {panic!("要保留安全诊断");};
    assert_eq!((error.stage,error.reason,error.code),("app_check","platform_policy",21001));
    assert!(!error.to_string().contains("CANARY"),"服务端正文不能回显");
    assert_eq!(server.requests.lock().expect("请求").len(),2,"旧接口也被拒后不能再查清单或循环");
}

/// 不这样会怎样：任意OAuth失败触发降级，旧接口失败循环，或异常旧token被接受。
#[tokio::test]
async fn app_token_compatibility_is_bounded_and_preserves_failure() {
    let raw=|status:&str,body:serde_json::Value| {
        let body=body.to_string();
        format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len())
    };
    for (status,code,reason) in [("400 Bad Request",20002,"invalid_client"),("400 Bad Request",20068,"invalid_scope"),("500 Internal Server Error",21001,"invalid_scope")] {
        let server=Server::raw(vec![raw(status,serde_json::json!({"code":code,"error":reason}))]).await;
        let error=OAuthClient::testing(&server.base).preflight(&app(),false).await.expect_err("其它错误不能回退");
        assert!(matches!(error,Error::FeishuOAuth(_)),"原始安全诊断须保留");
        assert_eq!(server.requests.lock().expect("请求").len(),1,"只有非5xx的21001能进行兼容请求");
    }
    for legacy in [
        serde_json::json!({"code":20002,"msg":"APP-SECRET-CANARY"}),
        serde_json::json!({"code":0,"tenant_access_token":"TOKEN-CANARY","expire":0}),
        serde_json::json!({"code":0,"expire":7200}),
        serde_json::json!({"tenant_access_token":"TOKEN-CANARY","expire":7200}),
    ] {
        let server=Server::raw(vec![raw("400 Bad Request",serde_json::json!({"code":21001,"error":"invalid_scope"})),raw("200 OK",legacy)]).await;
        let error=OAuthClient::testing(&server.base).preflight(&app(),false).await.expect_err("旧接口错误");
        assert!(!error.to_string().contains("CANARY"),"异常正文与token不可回显");
        assert_eq!(server.requests.lock().expect("请求").len(),2,"兼容失败不能继续查询或循环请求");
    }
}

/// 不这样会怎样：轮询缺scope后恢复链接无本次范围，用户打开只得到空权限页。
#[tokio::test]
async fn poll_scope_recovery_retains_requested_permissions() {
    let server=Server::responses(vec![device(),serde_json::json!({"code":20027,"error":"invalid_scope"}).to_string()]).await;
    let oauth=OAuthClient::testing(&server.base);
    let device=oauth.begin_with_scope(&app(),"space:document:retrieve drive:file:download").await.expect("设备请求");
    let Err(Error::FeishuPermission(issue))=oauth.poll(&app(),&device,&CancellationToken::new()).await else {panic!("缺权限应保留恢复信息");};
    assert_eq!(issue.required_any,vec!["space:document:retrieve","drive:file:download"],"必须保存请求时范围，不能后来猜测");
    assert!(issue.permission_url.as_deref().is_some_and(|u|u.contains("q=space%3Adocument%3Aretrieve%2Cdrive%3Afile%3Adownload")),"轮询恢复链接也要带范围");
}

/// 不这样会怎样：设备首步缺权限只报笼统授权失败，HTTP错误自由正文泄露秘密。
#[tokio::test]
async fn invalid_scope_has_application_recovery_and_read_request_is_minimal() {
    let body = serde_json::json!({"error":"invalid_scope","error_description":"APP-SECRET-CANARY","code":20027}).to_string();
    let server = Server::raw(vec![format!("HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len())]).await;
    let Error::FeishuPermission(issue) = OAuthClient::testing(&server.base).begin(&app(),false).await.err().expect("缺scope") else { panic!("需要恢复信息"); };
    assert_eq!(issue.kind, super::permissions::PermissionKind::ApplicationScope, "明确invalid_scope需要开通入口");
    assert_eq!(issue.required_any,vec!["space:document:retrieve","drive:file:download"],"设备请求缺权限入口必须携带本次真实范围");
    assert!(issue.permission_url.as_deref().is_some_and(|u|u.contains("q=space%3Adocument%3Aretrieve%2Cdrive%3Afile%3Adownload")),"不能只打开没有筛选项的后台页");
    let diagnostic = issue.oauth_diagnostic.as_ref().expect("授权阶段");
    assert_eq!((diagnostic.stage,diagnostic.code,diagnostic.http_status),("device_request",20027,400),"有恢复入口仍必须保留真实授权响应码");
    assert!(!issue.to_string().contains("CANARY"), "不得回显自由正文");
    let request = &server.requests.lock().expect("请求")[0].1;
    assert!(!request.contains("metadata") && request.contains("drive%3Afile%3Adownload") && !request.contains("offline_access"), "只读接口不需元数据或未确认刷新权限");
}

/// 不这样会怎样：旧大scope被飞书页面过滤成空清单，或任意scope扩权进入设备请求。
#[tokio::test]
async fn new_device_requests_only_operation_scopes_and_rejects_legacy_inputs() {
    for writable in [false,true] {
        let server=Server::responses(vec![device()]).await;
        let client=OAuthClient::testing(&server.base);
        client.begin(&app(),writable).await.expect("生成操作权限链接");
        let requests=server.requests.lock().expect("请求");
        let body=requests[0].1.split_once("\r\n\r\n").expect("表单").1;
        let form=url::form_urlencoded::parse(body.as_bytes()).collect::<HashMap<_,_>>();
        assert_eq!(form.get("scope").map(|s|s.as_ref()),Some(super::permissions::login_scopes(writable).join(" ").as_str()),"表单要发送完整细分范围，不能丢成一个大scope");
        assert!(!body.contains("drive%3Adrive+") && !body.contains("drive%3Adrive%3Areadonly"),"新授权不再依赖历史umbrella");
    }
    let server=Server::responses(vec![]).await;
    let client=OAuthClient::testing(&server.base);
    for invalid in ["drive:drive","drive:drive:readonly offline_access","offline_access","contact:user.base:readonly","drive:file"] {
        assert!(client.begin_with_scope(&app(),invalid).await.is_err(),"旧大scope或非云盘输入必须在发请求前拒绝");
    }
    assert!(server.requests.lock().expect("请求").is_empty(),"无效scope不能请求飞书");
}

/// 不这样会怎样：页面自动终止仍只报“授权被拒绝”，或者未知消息原文泄露秘密。
#[tokio::test]
async fn device_status_messages_are_classified_without_echoing_body() {
    for (message,reason) in [
        ("Unable to authorize. These permissions are restricted by your organization's security policy.","no_authorizable_scopes"),
        ("Unable to authorize. The app has pending scope split adaptation tasks.","scope_adaptation_required"),
        ("You are not the app owner and cannot authorize.","app_owner_required"),
        ("Unable to authorize. The app is pending approval.","app_review_pending"),
        ("APP-SECRET-CANARY","access_denied"),
    ] {
        let server=Server::responses(vec![device(),serde_json::json!({"error":"access_denied","code":20096,"error_description":message}).to_string()]).await;
        let client=OAuthClient::testing(&server.base);
        let device=client.begin(&app(),false).await.expect("首步");
        let Err(Error::FeishuOAuth(error))=client.poll(&app(),&device,&CancellationToken::new()).await else {panic!("安全诊断");};
        assert_eq!(error.reason,reason,"固定页面原因要区分，未知消息不能凭20096定性");
        assert_eq!(error.code,20096,"安全分类不能丢平台数值码");
        assert!(!serde_json::to_string(&error).expect("诊断").contains(message),"status_message原文不能泄漏到界面日志");
        assert_eq!(server.requests.lock().expect("请求").len(),2,"终止必须停止轮询与账号请求");
    }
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
