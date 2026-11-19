//! 首次连接先检查应用，不用用户 OAuth 成功来反推应用权限。
//! tenant token 仅用于读取自身应用信息，绝不拿它访问用户云盘或保存成用户登录态。
use serde::Serialize;
use super::auth::{AppCredentials, OAuthClient, Tokens, response_bytes, protocol, at_stage};
use super::permissions::{PermissionIssue, PermissionKind};
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all="snake_case")]
pub enum CheckState { Ready, Missing, Unavailable }

/// 仅投影与本产品有关的公开权限与受控权限页，应用成员、账号及自由正文不返回。
#[derive(Debug, Clone, Serialize)]
pub struct AppPreflight {
    pub state: CheckState,
    pub reason: &'static str,
    pub app_id: String,
    pub requested_scopes: Vec<String>,
    pub enabled_user_scopes: Vec<String>,
    pub refresh_enabled: Option<bool>,
    pub app_status: Option<i64>,
    pub http_status: u16,
    pub code: i64,
    pub permission_url: String,
    pub issue: Option<PermissionIssue>,
}
impl AppPreflight {
    fn unknown(app_id: &str, writable: bool, status: u16, code: i64, reason: &'static str) -> Result<Self> {
        let requested_scopes = requested(writable);
        // 查不到清单时链接必须带上管理权限，否则开通完工作权限仍然查不到
        let link = if reason == "management_scope_required" { super::permissions::setup_scopes(writable) } else { requested_scopes.clone() };
        let permission_url = super::permissions::permission_url(app_id, &link)?;
        Ok(Self {state:CheckState::Unavailable,reason,app_id:app_id.into(),requested_scopes,enabled_user_scopes:Vec::new(),refresh_enabled:None,app_status:None,http_status:status,code,permission_url,issue:None})
    }
    /// 检查结果仍显示缺项；用户主动开始后由飞书页面完成开通与授权，停用应用继续阻断。
    pub fn require_confirmation(&self, _manually_checked: bool) -> Result<()> {
        if self.reason=="app_unavailable" { Err(Error::FeishuPreflight(Box::new(self.clone()))) } else { Ok(()) }
    }
    /// 按工作模式请求权限；仅已确认开通时附加刷新权限。
    pub fn oauth_scope(&self) -> String { self.requested_scopes.join(" ") }
}
fn requested(writable: bool) -> Vec<String> { super::permissions::login_scopes(writable) }

impl OAuthClient {
    /// 不发设备授权，不写配置。查询自身应用需管理scope；缺该scope必须返回无法查询而非空清单。
    pub async fn preflight(&self, app: &AppCredentials, writable: bool) -> Result<AppPreflight> {
        let token: Tokens = self.application_token(app).await?;
        let resp = self.http.get(format!("{}/open-apis/application/v6/applications/me", self.api))
            .query(&[("lang","zh_cn"),("user_id_type","open_id")])
            .bearer_auth(&token.access_token).send().await.map_err(|e|at_stage(super::auth::network(e),"app_check"))?;
        let (status, bytes) = response_bytes(resp,256*1024).await.map_err(|e|at_stage(e,"app_check"))?;
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_|at_stage(protocol(),"app_check"))?;
        let code = value.get("code").and_then(|v|v.as_i64()).ok_or_else(||at_stage(protocol(),"app_check"))?;
        if matches!(code,99991672|210508) {
            return AppPreflight::unknown(&app.app_id,writable,status.as_u16(),code,"management_scope_required");
        }
        if status.as_u16()==403 {return AppPreflight::unknown(&app.app_id,writable,status.as_u16(),code,"query_denied");}
        // 应用凭据已经验证通过，到这里只是「读不到权限清单」。清单只是授权前的预检查，
        // 读不到就报「无法自动检查」并保留数值码，让用户仍可授权；当成硬失败的话，
        // 一个未知错误码就把整个接入挡在第一步。5xx 仍按服务端故障报错，让用户稍后重试。
        if status.is_server_error() {
            return Err(Error::FeishuOAuth(Box::new(super::auth::OAuthFailure {stage:"app_check",reason:"server_error",code,http_status:status.as_u16()})));
        }
        if !status.is_success() || code!=0 {
            return AppPreflight::unknown(&app.app_id,writable,status.as_u16(),code,"app_info_rejected");
        }
        let info = value.pointer("/data/app").ok_or_else(||at_stage(protocol(),"app_check"))?;
        if info.get("app_id").and_then(|v|v.as_str()) != Some(app.app_id.as_str()) { return Err(at_stage(protocol(),"app_check")); }
        let Some(scopes) = info.get("scopes").and_then(|v|v.as_array()) else {
            return AppPreflight::unknown(&app.app_id,writable,status.as_u16(),code,"scope_list_unavailable");
        };
        let mut enabled = Vec::new();
        for item in scopes {
            let scope = item.get("scope").and_then(|v|v.as_str()).ok_or_else(||at_stage(protocol(),"app_check"))?;
            if !super::permissions::allowed(scope) { continue; }
            let Some(types)=item.get("token_types").and_then(|v|v.as_array()) else {
                return AppPreflight::unknown(&app.app_id,writable,status.as_u16(),code,"identity_unclassified");
            };
            if types.is_empty() || types.iter().any(|v| !matches!(v.as_str(),Some("user"|"tenant"))) {
                return AppPreflight::unknown(&app.app_id,writable,status.as_u16(),code,"identity_unclassified");
            }
            if types.iter().any(|v|v.as_str()==Some("user")) && !enabled.iter().any(|s|s==scope) { enabled.push(scope.to_owned()); }
        }
        let mut report=AppPreflight::unknown(&app.app_id,writable,status.as_u16(),code,"scope_list_unavailable")?;
        report.enabled_user_scopes=enabled;
        report.app_status=info.get("status").and_then(|v|v.as_i64());
        report.refresh_enabled=Some(report.enabled_user_scopes.iter().any(|s|s=="offline_access"));
        // 新登录必须申请细分scope，不能复用会被新版页面过滤的历史大scope。
        let missing=report.requested_scopes.iter().filter(|s|!report.enabled_user_scopes.contains(s)).cloned().collect::<Vec<_>>();
        if !missing.is_empty() {
            report.state=CheckState::Missing; report.reason="work_scope_missing";
            // 展示首个缺项；完整请求组合在requested_scopes中，设备页一次性完成开通/授权。
            report.issue=Some(PermissionIssue::new(PermissionKind::ApplicationScope,&app.app_id,&[missing[0].as_str()]));
        }
        if matches!(report.app_status,Some(0|2)) {
            report.state=CheckState::Missing; report.reason="app_unavailable";
        } else if report.app_status != Some(1) {
            report.state=CheckState::Unavailable; report.reason="app_status_unavailable";
        } else if missing.is_empty() {
            report.state=CheckState::Ready; report.reason="checked";
        }
        if report.refresh_enabled==Some(true) && report.reason!="app_unavailable" {report.requested_scopes.push("offline_access".into());}
        report.permission_url=super::permissions::permission_url(&app.app_id,&report.requested_scopes)?;
        Ok(report)
    }
}
