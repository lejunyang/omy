//! GUI/CLI 共用的飞书位置注册与恢复，不把授权流程复制到两个外壳。
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use omy_config::{Config, SavedPlace};
use omy_secret::Protector;
use super::auth::{Account, AppCredentials, OAuthClient, Tokens, protocol};
use super::session::{Identity, SECRET_SERVICE, Session};
use super::store::{FeishuConfig, FeishuStore};
use crate::{Error, Result};

pub fn config_path(path: Option<&Path>) -> Result<PathBuf> {
    path.map(Path::to_owned).or_else(omy_config::config_path).ok_or_else(protocol)
}
pub fn root_folder(raw: &str) -> Result<String> {
    let raw = raw.trim();
    if raw.is_empty() { return Ok(String::new()); }
    let token = if raw.starts_with("https://") {
        let url = url::Url::parse(raw).map_err(|_| protocol())?;
        if !url.host_str().is_some_and(|h| h == "feishu.cn" || h.ends_with(".feishu.cn")) || !url.username().is_empty() || url.password().is_some() { return Err(protocol()); }
        let path = url.path().trim_end_matches('/');
        path.strip_prefix("/drive/folder/").filter(|t| !t.contains('/')).ok_or_else(protocol)?.to_owned()
    } else { raw.to_owned() };
    if token.len()>256 || token.is_empty() || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') { return Err(protocol()); }
    Ok(token)
}
fn load_config(path: &Path) -> Result<Config> {
    match Config::load_from(path) {
        Ok(c) => Ok(c),
        Err(omy_config::Error::Io { source, .. }) if source.kind()==std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(Error::Io(std::io::Error::other(e.to_string()))),
    }
}

/// 授权完成后收编；注册锁与刷新锁独立，网络不持配置锁。
pub async fn save(config: &Path, app: AppCredentials, account: Account, tokens: Tokens, label: &str, root: &str, writable: bool) -> Result<SavedPlace> {
    let protector: Arc<dyn Protector> = Arc::from(omy_secret::default_protector(SECRET_SERVICE).map_err(|_| Error::Unauthorized)?);
    save_with(config, app, account, tokens, label, root, writable, protector).await
}
#[allow(clippy::too_many_arguments)]
pub(super) async fn save_with(config: &Path, app: AppCredentials, account: Account, tokens: Tokens, label: &str, root: &str, writable: bool, protector: Arc<dyn Protector>) -> Result<SavedPlace> {
    let root = root_folder(root)?;
    let identity = Identity { app_id:app.app_id.clone(),account_id:account.account_id.clone(),root_folder:root };
    let lock_path = config.with_extension("feishu-registration");
    let _guard = tokio::task::spawn_blocking(move || omy_config::OperationLock::acquire(&lock_path,Duration::from_secs(65)))
        .await.map_err(|_| protocol())?.map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;
    let current = load_config(config)?;
    let public: omy_config::FeishuPlace = identity.clone().into();
    let existing = current.remote.places.iter().find(|p| p.kind=="feishu" && p.feishu.as_ref()==Some(&public));
    // 随机 id 不与 seq_of 的旧计数器竞争，跨 GUI/CLI 注册也不会撞同一个 session。
    let id = existing.map(|p| p.id.clone()).unwrap_or_else(|| format!("fs-{}",crate::virtuals::random_id()));
    let name = if label.trim().is_empty() { existing.map(|p| p.name.clone()).unwrap_or_else(|| format!("飞书 · {}",account.name)) } else { label.trim().to_owned() };
    if name.chars().count()>256 { return Err(protocol()); }
    let session = Session::new(Session::path(config,&id)?,identity,protector,OAuthClient::new()?);
    session.save_authorized(app,account,tokens).await?;
    let saved = SavedPlace { id, name, kind:"feishu".into(),url:String::new(),username:String::new(),vendor:String::new(),writable,secret:None,user_id:None,feishu:Some(public) };
    Config::update_at(config,|cfg| -> Result<()> {
        if let Some(p)=cfg.remote.places.iter_mut().find(|p| p.id==saved.id) {
            if p.kind!="feishu" || p.feishu!=saved.feishu { return Err(Error::Conflict); }
            *p=saved.clone();
        } else { cfg.remote.places.push(saved.clone()); }
        Ok(())
    })?;
    Ok(saved)
}

/// 冷启动不发网络；保护后端不可用时保留位置并在业务操作时报重新授权。
pub fn store(saved: &SavedPlace, config: &Path) -> Result<FeishuStore> {
    if saved.kind!="feishu" { return Err(protocol()); }
    let identity: Identity = saved.feishu.clone().ok_or_else(protocol)?.into();
    let oauth = OAuthClient::new()?;
    let session = omy_secret::default_protector(SECRET_SERVICE).ok().map(|p| {
        Session::path(config,&saved.id).map(|path| Arc::new(Session::new(path,identity.clone(),Arc::from(p),oauth.clone())))
    }).transpose()?;
    FeishuStore::with_client(FeishuConfig { identity,writable:saved.writable },session,oauth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::{Temp, MemoryProtector};
    use super::super::auth::now;
    fn tokens() -> Tokens { Tokens { access_token:"ACCESS-CANARY".into(),refresh_token:None,expires_at:now()+3600,refresh_expires_at:None,scope:"drive:drive".into() } }
    /// 不这样会怎样：重授权重复加位置或把并发设置/其它位置冲掉。
    #[tokio::test]
    async fn registration_deduplicates_identity_and_keeps_other_config() {
        let tmp=Temp::new(); let path=tmp.0.join("config.toml");
        let mut cfg=Config::default(); cfg.ui.theme="dark".into(); cfg.save_to(&path).expect("配置");
        let protector=Arc::new(MemoryProtector::default());
        let app=|| AppCredentials::new("cli_test".into(),"SECRET-CANARY".into()).expect("应用");
        let account=|| Account {account_id:"account-test".into(),name:"账号".into()};
        let a=save_with(&path,app(),account(),tokens(),"","root",true,protector.clone()).await.expect("收编");
        let b=save_with(&path,app(),account(),tokens(),"新名","root",false,protector.clone()).await.expect("重授权");
        assert_eq!(a.id,b.id,"同身份重授权不重复加位置");
        save_with(&path,app(),account(),tokens(),"另一根","other",true,protector).await.expect("不同根");
        let cfg=Config::load_from(&path).expect("配置");
        assert_eq!(cfg.remote.places.len(),2,"不同根必须独立注册");
        assert_eq!(cfg.ui.theme,"dark","授权不能回退设置");
        assert!(!std::fs::read_to_string(path).expect("文本").contains("CANARY"),"配置中不含 App Secret 或令牌");
    }
    /// 不这样会怎样：把 docx/wiki URL 当文件夹上传点或任意网络地址。
    #[test]
    fn root_accepts_only_folder_url_or_token() {
        assert_eq!(root_folder("https://example.feishu.cn/drive/folder/fldtest?x=1").expect("目录"),"fldtest");
        for raw in ["https://evil.example/drive/folder/f", "https://example.feishu.cn/wiki/w", "../f", "fs:folder:f"] { assert!(root_folder(raw).is_err(),"错误类型和穿越必须拒绝"); }
    }
}
