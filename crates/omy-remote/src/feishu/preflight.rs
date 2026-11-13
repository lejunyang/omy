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
        let permission_url = super::permissions::permission_url(app_id, &requested_scopes)?;
        Ok(Self {state:CheckState::Unavailable,reason,app_id:app_id.into(),requested_scopes,enabled_user_scopes:Vec::new(),refresh_enabled:None,app_status:None,http_status:status,code,permission_url,issue:None})
    }
    /// 明确缺项不允许继续；无法自动查全时必须由调用方确认已在后台核对。
    pub fn require_confirmation(&self, manually_checked: bool) -> Result<()> {
        match self.state {
            CheckState::Ready => Ok(()),
            CheckState::Missing => Err(Error::FeishuPreflight(Box::new(self.clone()))),
            CheckState::Unavailable if manually_checked => Ok(()),
            CheckState::Unavailable => Err(Error::FeishuPreflight(Box::new(self.clone()))),
        }
    }
    /// 只请求已确认开通的工作权限；刷新缺失不阻止短期使用，也不偷加未知权限。
    pub fn oauth_scope(&self) -> String { self.requested_scopes.join(" ") }
}
fn requested(writable: bool) -> Vec<String> {
    vec![if writable {"drive:drive"} else {"drive:drive:readonly"}.to_owned()]
}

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
        if !status.is_success() || code!=0 {
            return Err(Error::FeishuOAuth(Box::new(super::auth::OAuthFailure {stage:"app_check",reason:"other",code,http_status:status.as_u16()})));
        }
        let info = value.pointer("/data/app").ok_or_else(||at_stage(protocol(),"app_check"))?;
        if info.get("app_id").and_then(|v|v.as_str()) != Some(app.app_id.as_str()) { return Err(at_stage(protocol(),"app_check")); }
        let Some(scopes) = info.get("scopes").and_then(|v|v.as_array()) else {
            return AppPreflight::unknown(&app.app_id,writable,status.as_u16(),code,"scope_list_unavailable");
        };
        let mut enabled = Vec::new();
        for item in scopes {
            let scope = item.get("scope").and_then(|v|v.as_str()).ok_or_else(||at_stage(protocol(),"app_check"))?;
            if !["drive:drive", "drive:drive:readonly", "offline_access"].contains(&scope) { continue; }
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
        let work_scope=if writable {"drive:drive"} else if report.enabled_user_scopes.iter().any(|s|s=="drive:drive:readonly") {"drive:drive:readonly"} else {"drive:drive"};
        let has_work_scope=report.enabled_user_scopes.iter().any(|s|s==work_scope);
        if has_work_scope {report.requested_scopes=vec![work_scope.to_owned()];}
        if !has_work_scope {
            report.state=CheckState::Missing; report.reason="work_scope_missing";
            report.issue=Some(PermissionIssue::new(PermissionKind::ApplicationScope,&app.app_id, if writable {&["drive:drive"]} else {&["drive:drive:readonly","drive:drive"]}));
        } else if matches!(report.app_status,Some(0|2)) {
            report.state=CheckState::Missing; report.reason="app_unavailable";
        } else if report.app_status != Some(1) {
            report.reason="app_status_unavailable";
        } else {
            report.state=CheckState::Ready; report.reason="checked";
            report.requested_scopes=vec![work_scope.to_owned()];
            if report.refresh_enabled==Some(true) {report.requested_scopes.push("offline_access".into());}
        }
        Ok(report)
    }
}
