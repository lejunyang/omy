//! 权限诊断只使用实际 scope 和已知错误字段，不把请求过的权限当成已授予。
//! 官方 helps 中的 URL 不直接打开：按当前应用和白名单权限重建，避免错误正文带出秘密或任意地址。
use serde::Serialize;
use super::auth::Tokens;
use crate::{Error, Result};
use crate::telegram::{QrMatrix, encode_matrix};

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionKind { ApplicationScope, AuthorizationScope, Resource }

#[derive(Debug, Clone, Serialize)]
pub struct PermissionIssue {
    pub kind: PermissionKind,
    pub app_id: String,
    /// 同一接口的权限是“任一即可”，不能要求把所有替代权限都申请一遍。
    pub required_any: Vec<String>,
    pub permission_url: Option<String>,
    pub qr: Option<QrMatrix>,
    /// 仅 OAuth 授权过程中携带安全阶段/数值码，普通云盘恢复保持旧载荷。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_diagnostic: Option<super::auth::OAuthFailure>,
}
impl std::fmt::Display for PermissionIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self.kind {
            PermissionKind::ApplicationScope => "飞书应用缺少 API 权限，请开通并完成必要的发布/审核后重新授权",
            PermissionKind::AuthorizationScope => "飞书当前登录未获得所需权限，请检查应用开通状态并重新授权",
            PermissionKind::Resource => "飞书拒绝访问此文件或文件夹，请检查当前用户的资源权限或企业安全策略；这不是已确认的应用权限缺失",
        };
        write!(f, "{message}")?;
        if !self.required_any.is_empty() { write!(f, "；所需权限（任一即可）：{}", self.required_any.join(", "))?; }
        if let Some(url) = &self.permission_url { write!(f, "；开通入口：{url}")?; }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ScopeCheck {
    pub operation: &'static str,
    pub granted: bool,
    pub required_any: Vec<String>,
}
#[derive(Debug, Clone, Serialize)]
pub struct PermissionReport {
    pub app_id: String,
    pub root_folder: String,
    pub configured_writable: bool,
    pub granted_scopes: Vec<String>,
    pub checks: Vec<ScopeCheck>,
    pub refresh_granted: bool,
    /// 只读列目录实测；上传/删除不做变更探针，文件下载也不由目录列表成功推断。
    pub directory_access: &'static str,
    pub issue: Option<PermissionIssue>,
}

pub const LIST: &[&str] = &["drive:drive", "drive:drive:readonly", "space:document:retrieve"];
pub const DOWNLOAD: &[&str] = &["drive:drive", "drive:drive:readonly", "drive:file", "drive:file:download", "drive:file:readonly"];
pub const UPLOAD: &[&str] = &["drive:drive", "drive:file", "drive:file:upload"];
pub const CREATE_DIR: &[&str] = &["drive:drive", "space:folder:create"];
pub const DELETE: &[&str] = &["drive:drive", "space:document:delete"];
fn allowed(scope: &str) -> bool {
    LIST.iter().chain(DOWNLOAD).chain(UPLOAD).chain(CREATE_DIR).chain(DELETE)
        .copied().chain(["offline_access", "drive:drive.metadata:readonly"]).any(|s| s == scope)
}
fn clean_scopes<'a>(scopes: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut clean = Vec::new();
    for s in scopes.into_iter().take(64).filter(|s| allowed(s)) {
        if !clean.iter().any(|v| v == s) { clean.push(s.to_owned()); }
    }
    clean
}
pub fn permission_url(app_id: &str, scopes: &[String]) -> Result<String> {
    // 只允许公开应用标识，拒斜杠/转义/控制字符；绝不接收前端提供的任意 URL。
    if !app_id.starts_with("cli_") || app_id.len() > 256 || app_id.len() <= 4
        || !app_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') { return Err(super::auth::protocol()); }
    let scopes = clean_scopes(scopes.iter().map(String::as_str));
    let mut url = url::Url::parse(&format!("https://open.feishu.cn/app/{app_id}/auth")).map_err(|_| super::auth::protocol())?;
    if !scopes.is_empty() { url.query_pairs_mut().append_pair("q", &scopes.join(",")).append_pair("op_from", "openapi"); }
    Ok(url.into())
}
impl PermissionIssue {
    pub fn new(kind: PermissionKind, app_id: &str, scopes: &[&str]) -> Self {
        let required_any = clean_scopes(scopes.iter().copied());
        let permission_url = if kind == PermissionKind::Resource { None } else { permission_url(app_id, &required_any).ok() };
        let qr = permission_url.as_deref().and_then(|url| encode_matrix(url).ok());
        Self { kind, app_id: app_id.to_owned(), required_any, permission_url, qr, oauth_diagnostic: None }
    }
    /// OAuth 缺 scope 仍保留权限恢复，同时不能丢掉原始失败阶段和数值码。
    pub fn with_oauth(mut self, diagnostic: super::auth::OAuthFailure) -> Self { self.oauth_diagnostic = Some(diagnostic); self }
    pub fn error(self) -> Error { Error::FeishuPermission(Box::new(self)) }
}
pub fn has_any(tokens: &Tokens, scopes: &[&str]) -> bool { scopes.iter().any(|s| tokens.has_scope(s)) }
pub fn require(tokens: &Tokens, app_id: &str, scopes: &[&str]) -> Result<()> {
    if has_any(tokens, scopes) { Ok(()) } else { Err(PermissionIssue::new(PermissionKind::AuthorizationScope, app_id, scopes).error()) }
}
pub fn require_login(tokens: &Tokens, app_id: &str, writable: bool) -> Result<()> {
    // 登录只检查本产品申请的工作模式。offline_access 缺失仅提示，不阻止有效期内使用。
    require(tokens, app_id, if writable { &["drive:drive"] } else { &["drive:drive", "drive:drive:readonly"] })
}
pub fn report(tokens: &Tokens, app_id: &str, root: &str, writable: bool) -> PermissionReport {
    let checks = [("list", LIST), ("download", DOWNLOAD), ("upload", UPLOAD), ("create_dir", CREATE_DIR), ("delete", DELETE)]
        .into_iter().map(|(operation, scopes)| ScopeCheck { operation, granted: has_any(tokens, scopes), required_any: scopes.iter().map(|s| (*s).to_owned()).collect() }).collect();
    PermissionReport { app_id: app_id.into(), root_folder: root.into(), configured_writable: writable,
        granted_scopes: clean_scopes(tokens.scope.split_ascii_whitespace()), checks, refresh_granted: tokens.has_scope("offline_access"),
        directory_access: "not_checked", issue: None }
}

/// 只接纳官方结构化缺 scope 信号及本产品的权限白名单，不解析 msg 中的自由文本。
pub(crate) fn from_api(value: &serde_json::Value, app_id: &str) -> Option<PermissionIssue> {
    let code = value.get("code").and_then(|v| v.as_i64());
    let (kind, violation_type) = match code {
        Some(99991672 | 1061073) => (PermissionKind::ApplicationScope, "action_scope_required"),
        Some(99991679) => (PermissionKind::AuthorizationScope, "action_privilege_required"),
        _ => return None,
    };
    let scopes = value.pointer("/error/permission_violations").and_then(|v| v.as_array())
        .into_iter().flatten().take(64).filter(|v| v.get("type").and_then(|v| v.as_str()) == Some(violation_type))
        .filter_map(|v| v.get("subject").and_then(|v| v.as_str())).filter(|s| allowed(s)).collect::<Vec<_>>();
    // 无明确缺项也能给当前应用的权限管理页，但不能凭名字猜一个权限。
    Some(PermissionIssue::new(kind, app_id, &scopes))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tokens(scope: &str) -> Tokens { Tokens { access_token: "ACCESS-CANARY".into(), refresh_token: None, expires_at: super::super::auth::now()+3600, refresh_expires_at: None, scope: scope.into() } }
    /// 不这样会怎样：scope 裁剪后仍声明可读/可写，或把替代权限当成全部必需。
    #[test]
    fn actual_scopes_are_checked_per_operation_and_refresh_is_optional() {
        let t = tokens("drive:drive:readonly");
        assert!(require_login(&t,"cli_test",false).is_ok(), "无 offline_access 不应拒绝短期使用");
        assert!(matches!(require_login(&t,"cli_test",true),Err(Error::FeishuPermission(_))), "只读不能误当可写");
        assert!(require_login(&tokens("drive:drive.metadata:readonly"),"cli_test",false).is_err(), "仅元数据不能下载文件");
        let r = report(&tokens("space:document:retrieve drive:file:download"),"cli_test","folder",false);
        assert!(r.checks.iter().filter(|c| c.operation == "list" || c.operation == "download").all(|c| c.granted), "公开替代 scope 是或关系");
        assert!(!r.checks.iter().find(|c| c.operation == "upload").expect("上传项").granted && !r.refresh_granted, "下载权限不能自动扩大成上传");
    }
    /// 不这样会怎样：99991679 被误认为资源或应用缺 scope，错指引到开通权限。
    #[test]
    fn user_privilege_shortage_is_not_application_scope_shortage() {
        let value = serde_json::json!({"code":99991679,"msg":"SECRET-CANARY", "error":{"permission_violations":[
            {"type":"action_privilege_required","subject":"drive:drive:readonly"},
            {"type":"action_scope_required","subject":"drive:drive"},
            {"type":"action_privilege_required","subject":"SECRET-CANARY"}]}});
        let issue = from_api(&value,"cli_test").expect("用户授权不足");
        assert_eq!(issue.kind, PermissionKind::AuthorizationScope, "用户授权不足不等于应用未开通");
        assert_eq!(issue.required_any,vec!["drive:drive:readonly"], "只接纳正确类型的白名单缺项");
        assert!(!serde_json::to_string(&issue).expect("诊断").contains("CANARY"), "自由正文和未知 subject 不能回显");
    }

    /// 不这样会怎样：恶意 helps/自由正文被拿来打开浏览器、泄漏凭据或篡改应用标识。
    #[test]
    fn recovery_link_uses_only_current_app_and_known_structured_scopes() {
        let v = serde_json::json!({"code":99991672,"msg":"ACCESS-CANARY", "error":{"permission_violations":[
            {"type":"action_scope_required","subject":"drive:file:upload"}, {"type":"action_scope_required","subject":"drive:file:upload"},
            {"type":"action_scope_required","subject":"APP-SECRET-CANARY"}, {"type":"other","subject":"drive:drive"}],
            "helps":[{"url":"https://attacker.invalid/?token=ACCESS-CANARY"}]}});
        let issue = from_api(&v,"cli_test").expect("缺权限");
        assert_eq!(issue.required_any,vec!["drive:file:upload"], "只接纳白名单、去重和正确字段类型");
        let link = issue.permission_url.as_deref().expect("开通入口");
        let url = url::Url::parse(link).expect("URL");
        assert_eq!(url.host_str(),Some("open.feishu.cn"), "不能打开 helps 的任意域名");
        assert_eq!(url.path(),"/app/cli_test/auth", "不能串用其它应用");
        assert_eq!(url.query_pairs().find(|(k,_)| k=="q").map(|(_,v)|v.into_owned()),Some("drive:file:upload".into()), "scope 必须安全编码");
        let public = serde_json::to_string(&issue).expect("公开诊断");
        assert!(!public.contains("CANARY") && !public.contains("attacker"), "诊断不能回显自由文本/秘密");
        assert_eq!(issue.qr,Some(encode_matrix(link).expect("二维码")), "二维码必须编码同一条受控链接");
        for bad in ["cli_test/../../x", "https://bad", "cli_test?token=secret", "cli_test\n"] { assert!(permission_url(bad,&[]).is_err(), "应用 ID 不能成为路径注入"); }
        assert!(from_api(&serde_json::json!({"code":1061004}),"cli_test").is_none(), "资源拒绝不能错判为应用缺权限");
        let resource = PermissionIssue::new(PermissionKind::Resource,"cli_test",&[]);
        assert!(resource.permission_url.is_none() && resource.qr.is_none(), "资源拒绝不应诱导扩大 API 权限");
        assert!(!issue.error().is_retryable(), "缺权限不能自动重试");
    }
}
