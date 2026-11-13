//! 飞书 OAuth 设备授权。只实现明确的 Bearer 流程，DPoP 令牌绝不冒充 Bearer。
//! 协议以飞书官方 CLI device_flow.go 与 OAuth v3 文档为依据。

use std::time::{Duration, SystemTime, UNIX_EPOCH};
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};
use crate::{Error, Result};

pub const READ_SCOPE: &str = "drive:drive:readonly offline_access";
pub const WRITE_SCOPE: &str = "drive:drive offline_access";
const MAX_JSON: usize = 256 * 1024;

/// 仅包含固定阶段、白名单原因与数值码，服务端 error_description 不进入日志或 IPC。
#[derive(Debug, Clone, Serialize)]
pub struct OAuthFailure {
    pub stage: &'static str,
    pub reason: &'static str,
    pub code: i64,
    pub http_status: u16,
}
impl std::fmt::Display for OAuthFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f,"飞书授权流程失败（阶段 {}，原因 {}，HTTP {}，代码 {}）；这不是已确认的云盘资源权限不足",self.stage,self.reason,self.http_status,self.code)
    }
}

impl OAuthFailure {
    /// 固定错误分类，不复制协议错误的自由正文、路径、账号或凭据。
    pub fn from_error(error: &Error, stage: &'static str) -> Self {
        if let Error::FeishuOAuth(diagnostic) = error { return (**diagnostic).clone(); }
        if let Error::FeishuPermission(issue) = error && let Some(diagnostic) = &issue.oauth_diagnostic { return diagnostic.clone(); }
        let reason = match error {
            Error::Network(_) => "network_error",
            Error::Unauthorized => "authentication_failed",
            Error::Forbidden | Error::FeishuPermission(_) => "request_denied",
            Error::Io(_) | Error::Conflict => "storage_error",
            Error::Unsupported("feishu_token_type") => "unsupported_token_type",
            Error::Protocol(_) => "response_invalid",
            _ => "other",
        };
        Self { stage, reason, code: 0, http_status: 0 }
    }
}

/// 对授权阶段补安全上下文；已确认的权限恢复与结果不确定契约保持原样。
pub fn at_stage(error: Error, stage: &'static str) -> Error {
    match error {
        Error::FeishuOAuth(_) | Error::FeishuPermission(_) | Error::Uncertain(_) | Error::Unsupported(_) => error,
        _ => Error::FeishuOAuth(Box::new(OAuthFailure::from_error(&error, stage))),
    }
}

/// 应用秘密只有 Rust 侧持有，不允许派生 Debug。
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct AppCredentials {
    pub app_id: String,
    pub app_secret: String,
}
impl AppCredentials {
    pub fn new(app_id: String, app_secret: String) -> Result<Self> {
        let credentials = Self { app_id, app_secret };
        if credentials.app_id.is_empty() || credentials.app_id.len() > 256 || !credentials.app_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || credentials.app_secret.is_empty() || credentials.app_secret.len() > 4096 {
            return Err(Error::Protocol("飞书应用凭据格式无效".into()));
        }
        Ok(credentials)
    }
}

/// 只返回非秘密的账号信息，不收集手机号、邮箱或通讯录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub account_id: String,
    pub name: String,
}

#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: u64,
    pub refresh_expires_at: Option<u64>,
    pub scope: String,
}
impl Tokens {
    pub fn usable(&self) -> bool { self.expires_at > now().saturating_add(60) }
    pub fn has_scope(&self, scope: &str) -> bool { self.scope.split_ascii_whitespace().any(|s| s == scope) }
}

/// 展示给用户的链接与验证码，不带 device_code 或 App Secret。
#[derive(Debug, Clone, Serialize)]
pub struct DevicePrompt {
    pub verification_uri: String,
    pub user_code: String,
    pub expires_in: u64,
    pub interval: u64,
}

pub struct DeviceAuthorization {
    pub prompt: DevicePrompt,
    device_code: Zeroizing<String>,
    deadline: tokio::time::Instant,
}

#[derive(Clone)]
pub struct OAuthClient {
    pub(crate) http: Client,
    accounts: String,
    pub(crate) api: String,
}
impl OAuthClient {
    pub fn new() -> Result<Self> { Self::build("https://accounts.feishu.cn", "https://open.feishu.cn") }
    fn build(accounts: &str, api: &str) -> Result<Self> {
        let http = Client::builder().timeout(Duration::from_secs(30))
            .retry(reqwest::retry::never())
            .no_gzip().no_brotli().no_deflate().no_zstd()
            // 账号凭据不得随着重定向发到未知目标；云盘也只走已确认的公开 API。
            .redirect(reqwest::redirect::Policy::none()).build().map_err(network)?;
        Ok(Self { http, accounts: accounts.into(), api: api.into() })
    }
    #[cfg(test)]
    pub(crate) fn testing(base: &str) -> Self { Self::build(base, base).expect("测试客户端") }

    /// 只获取应用身份凭据用于查询应用开通状态，不请求用户登录、不访问云盘。
    pub(crate) async fn application_token(&self, app: &AppCredentials) -> Result<Tokens> {
        self.token(&[("grant_type","client_credentials"),("client_id",&app.app_id),("client_secret",&app.app_secret)],"app_check").await.map_err(|e|at_stage(e,"app_check"))?.into_tokens("app_check")
    }

    pub async fn begin(&self, app: &AppCredentials, writable: bool) -> Result<DeviceAuthorization> {
        self.begin_with_scope(app, if writable {WRITE_SCOPE} else {READ_SCOPE}).await
    }
    /// scope 只能来自本产品工作模式或已验证的预检查结果，拒绝任意扩权输入。
    pub async fn begin_with_scope(&self, app: &AppCredentials, scope: &str) -> Result<DeviceAuthorization> {
        let scopes: Vec<_> = scope.split_ascii_whitespace().collect();
        if scopes.is_empty() || scopes.len()>2 || !scopes.iter().all(|s|matches!(*s,"drive:drive"|"drive:drive:readonly"|"offline_access"))
            || !scopes.iter().any(|s|matches!(*s,"drive:drive"|"drive:drive:readonly")) {return Err(protocol());}
        let resp = self.http.post(format!("{}/oauth/v1/device_authorization", self.accounts))
            .basic_auth(&app.app_id, Some(&app.app_secret))
            .form(&[("client_id", app.app_id.as_str()), ("scope", scope)])
            .send().await.map_err(network)?;
        let (status, bytes) = response_bytes(resp, MAX_JSON).await?;
        let mut data: DeviceResponse = serde_json::from_slice(&bytes).map_err(|_| protocol())?;
        if !status.is_success() || data.code != 0 || data.error.is_some() {
            if matches!(data.error.as_deref(), Some("invalid_scope")) || data.code == 20027 {
                return Err(super::permissions::PermissionIssue::new(super::permissions::PermissionKind::ApplicationScope, &app.app_id, &[])
                    .with_oauth(OAuthFailure {stage:"device_request",reason:"invalid_scope",code:data.code,http_status:status.as_u16()}).error());
            }
            return Err(oauth_error("device_request", status.as_u16(), data.code, data.error.as_deref()));
        }
        let uri = data.verification_uri_complete.take().filter(|s| !s.is_empty()).unwrap_or_else(|| std::mem::take(&mut data.verification_uri));
        let url = url::Url::parse(&uri).map_err(|_| protocol())?;
        if url.scheme() != "https" || url.host_str() != Some("accounts.feishu.cn") || !url.username().is_empty() || url.password().is_some() {
            return Err(Error::Protocol("飞书授权链接不是官方 HTTPS 地址".into()));
        }
        let expires_in = data.expires_in.filter(|n| (1..=3600).contains(n)).ok_or_else(protocol)?;
        let interval = data.interval.unwrap_or(5);
        if data.device_code.is_empty() || data.device_code.len() > 8192 || !(1..=60).contains(&interval) { return Err(protocol()); }
        Ok(DeviceAuthorization {
            prompt: DevicePrompt { verification_uri: uri, user_code: std::mem::take(&mut data.user_code), expires_in, interval },
            device_code: Zeroizing::new(std::mem::take(&mut data.device_code)),
            deadline: tokio::time::Instant::now() + Duration::from_secs(expires_in),
        })
    }

    pub async fn poll(&self, app: &AppCredentials, device: &DeviceAuthorization, cancel: &CancellationToken) -> Result<Tokens> {
        let mut interval = device.prompt.interval;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return Err(oauth_error("token_poll", 0, 0, Some("cancelled"))),
                _ = tokio::time::sleep_until(device.deadline) => return Err(oauth_error("token_poll", 0, 0, Some("expired_token"))),
                _ = tokio::time::sleep(Duration::from_secs(interval)) => {}
            }
            let form = [
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("device_code", device.device_code.as_str()),
                ("client_id", app.app_id.as_str()), ("client_secret", app.app_secret.as_str()),
            ];
            let request = self.token(&form, "token_poll");
            let data = tokio::select! {
                _ = cancel.cancelled() => return Err(oauth_error("token_poll", 0, 0, Some("cancelled"))),
                _ = tokio::time::sleep_until(device.deadline) => return Err(oauth_error("token_poll", 0, 0, Some("expired_token"))),
                result = request => result?,
            };
            match data.error.as_deref() {
                Some("authorization_pending") => {}
                Some("slow_down") => { interval = interval.saturating_add(5); }
                Some("invalid_scope") => return Err(super::permissions::PermissionIssue::new(super::permissions::PermissionKind::ApplicationScope, &app.app_id, &[])
                    .with_oauth(OAuthFailure {stage:"token_poll",reason:"invalid_scope",code:data.code,http_status:data.http_status}).error()),
                Some(error) => return Err(oauth_error("token_poll", data.http_status, data.code, Some(error))),
                None => return data.into_tokens("token_poll"),
            }
        }
    }

    /// 单次刷新不重试：请求是否已被服务端消费不确定时，应重新授权。
    pub async fn refresh(&self, app: &AppCredentials, tokens: &Tokens) -> Result<Tokens> {
        if !tokens.refresh_expires_at.is_some_and(|n| n > now()) { return Err(Error::Unauthorized); }
        let refresh = tokens.refresh_token.as_deref().filter(|s| !s.is_empty()).ok_or(Error::Unauthorized)?;
        self.token(&[("grant_type", "refresh_token"), ("refresh_token", refresh),
            ("client_id", &app.app_id), ("client_secret", &app.app_secret)], "refresh").await?.into_tokens("refresh")
    }

    async fn token(&self, form: &[(&str, &str)], stage: &'static str) -> Result<TokenResponse> {
        let resp = self.http.post(format!("{}/oauth/v3/token", self.accounts)).form(form).send().await.map_err(network)?;
        let (status, bytes) = response_bytes(resp, MAX_JSON).await?;
        let mut data: TokenResponse = serde_json::from_slice(&bytes).map_err(|_| protocol())?;
        data.http_status = status.as_u16();
        if !status.is_success() && data.error.is_none() { return Err(oauth_error(stage, status.as_u16(), data.code, None)); }
        Ok(data)
    }

    pub async fn account(&self, tokens: &Tokens, app_id: &str) -> Result<Account> {
        let resp = self.http.get(format!("{}/open-apis/authen/v1/user_info", self.api))
            .bearer_auth(&tokens.access_token).send().await.map_err(|e| at_stage(network(e), "account"))?;
        let (status, bytes) = response_bytes(resp, MAX_JSON).await.map_err(|e| at_stage(e, "account"))?;
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| at_stage(protocol(), "account"))?;
        if let Some(issue) = super::permissions::from_api(&value, app_id) {
            return Err(issue.with_oauth(OAuthFailure {stage:"account",reason:"request_denied",code:value.get("code").and_then(|v|v.as_i64()).unwrap_or(0),http_status:status.as_u16()}).error());
        }
        let code = value.get("code").and_then(|v| v.as_i64());
        if !status.is_success() || code != Some(0) {
            // 身份接口还没有读云盘；其 403 不能被 api_data 的资源拒绝分支误分类。
            let reason = match status.as_u16() { 401 => "authentication_failed", 403 => "request_denied", _ => "other" };
            return Err(Error::FeishuOAuth(Box::new(OAuthFailure { stage: "account", reason, code: code.unwrap_or(0), http_status: status.as_u16() })));
        }
        let data = value.get("data").ok_or_else(|| at_stage(protocol(), "account"))?;
        let account_id = data.get("open_id").and_then(|v| v.as_str()).filter(|v| !v.is_empty()).ok_or_else(|| at_stage(protocol(), "account"))?.to_owned();
        let name = data.get("name").and_then(|v| v.as_str()).unwrap_or("飞书").to_owned();
        Ok(Account { account_id, name })
    }
}

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
struct DeviceResponse {
    #[serde(default)] code: i64,
    error: Option<String>,
    #[serde(default)] device_code: String,
    #[serde(default)] user_code: String,
    #[serde(default)] verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_in: Option<u64>, interval: Option<u64>,
}

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
struct TokenResponse {
    #[serde(skip)] http_status: u16,
    #[serde(default)] code: i64,
    error: Option<String>,
    #[serde(default)] access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>, refresh_token_expires_in: Option<u64>,
    #[serde(default)] token_type: String,
    #[serde(default)] scope: String,
}
impl TokenResponse {
    fn into_tokens(mut self, stage: &'static str) -> Result<Tokens> {
        if self.code != 0 || self.error.is_some() { return Err(oauth_error(stage, self.http_status, self.code, self.error.as_deref())); }
        if !self.token_type.eq_ignore_ascii_case("bearer") { return Err(Error::Unsupported("feishu_token_type")); }
        if self.access_token.is_empty() || self.access_token.len() > 65536 { return Err(protocol()); }
        let ttl = self.expires_in.filter(|n| *n > 0).ok_or_else(protocol)?;
        let expires_at = now().checked_add(ttl).ok_or_else(protocol)?;
        let refresh_expires_at = match self.refresh_token.as_deref() {
            Some(t) if !t.is_empty() && t.len() <= 65536 => Some(now().checked_add(self.refresh_token_expires_in.filter(|n| *n > 0).ok_or_else(protocol)?).ok_or_else(protocol)?),
            None => None,
            _ => return Err(protocol()),
        };
        Ok(Tokens { access_token: std::mem::take(&mut self.access_token), refresh_token: self.refresh_token.take(),
            expires_at, refresh_expires_at, scope: std::mem::take(&mut self.scope) })
    }
}

pub(crate) fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) }
pub(crate) fn network(e: reqwest::Error) -> Error {
    // 不回传 URL、响应正文或 SDK error 的嵌套对象，避免凭据回显进入日志。
    Error::Network(if e.is_timeout() { "飞书请求超时" } else { "飞书连接失败" }.into())
}
pub(crate) fn protocol() -> Error { Error::Protocol("飞书响应结构无效".into()) }
fn oauth_error(stage: &'static str, http_status: u16, code: i64, error: Option<&str>) -> Error {
    // access_denied 只能证明这次授权没有获准，不能断言用户点了拒绝，更不能说云盘没权限。
    let reason = match error {
        Some("access_denied") => "access_denied",
        Some("expired_token") => "expired_token",
        Some("cancelled") => "cancelled",
        Some("invalid_grant") => "invalid_grant",
        Some("invalid_client") => "invalid_client",
        Some("invalid_scope") => "invalid_scope",
        Some("server_error") => "server_error",
        Some("unsupported_grant_type") => "unsupported_grant_type",
        _ => match code { 20002 => "invalid_client", 20009 | 20010 | 20048 | 20069 => "app_unavailable", 20027 | 20068 => "invalid_scope", 20036 => "unsupported_grant_type", 20050 | 20072 => "server_error", _ => "other" },
    };
    Error::FeishuOAuth(Box::new(OAuthFailure { stage, reason, code, http_status }))
}

pub(crate) async fn response_bytes(mut resp: Response, limit: usize) -> Result<(reqwest::StatusCode, Zeroizing<Vec<u8>>)> {
    let status = resp.status();
    if resp.content_length().is_some_and(|n| n > limit as u64) { return Err(protocol()); }
    let mut bytes = Zeroizing::new(Vec::new());
    while let Some(chunk) = resp.chunk().await.map_err(network)? {
        if chunk.len() > limit.saturating_sub(bytes.len()) { return Err(protocol()); }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, bytes))
}

pub(crate) async fn api_data(resp: Response, app_id: &str) -> Result<serde_json::Value> {
    let (status, bytes) = response_bytes(resp, 8 * 1024 * 1024).await?;
    // 403 也可能携带明确缺 scope 与恢复字段，不能先丢正文；自由文本和 helps 不回显。
    let parsed = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
    if let Some(issue) = parsed.as_ref().and_then(|v| super::permissions::from_api(v, app_id)) { return Err(issue.error()); }
    if status == reqwest::StatusCode::UNAUTHORIZED { return Err(Error::Unauthorized); }
    if status == reqwest::StatusCode::FORBIDDEN {
        return Err(super::permissions::PermissionIssue::new(super::permissions::PermissionKind::Resource, app_id, &[]).error());
    }
    if status == reqwest::StatusCode::NOT_FOUND { return Err(Error::NotFound("飞书对象".into())); }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS { return Err(Error::RateLimited); }
    let data = parsed.ok_or_else(protocol)?;
    match data.get("code").and_then(|v| v.as_i64()) {
        Some(0) if status.is_success() => Ok(data.get("data").cloned().unwrap_or(serde_json::Value::Null)),
        Some(1061005 | 99991663 | 99991664 | 99991668 | 20005) => Err(Error::Unauthorized),
        Some(1061004 | 1063002 | 91204) => Err(super::permissions::PermissionIssue::new(super::permissions::PermissionKind::Resource, app_id, &[]).error()),
        Some(1061003 | 1061007 | 91203) => Err(Error::NotFound("飞书对象".into())),
        Some(1061045 | 1063006) => Err(Error::RateLimited),
        Some(1061022) => Err(Error::Conflict),
        Some(code) => Err(Error::Protocol(format!("飞书 API 错误代码 {code}"))),
        None => Err(protocol()),
    }
}
