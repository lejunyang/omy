//! 机器保护的飞书登录态。网络刷新不持配置写锁；独立 OS 锁覆盖读取、刷新与原子存档。
//! refresh_token 单次使用：先写 pending，再发网络，断线或崩溃后不重放旧凭据。
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use omy_secret::{Envelope, Protector};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use zeroize::Zeroizing;
use super::auth::{Account, AppCredentials, OAuthClient, Tokens, protocol};
use crate::{Error, Result};

pub const SECRET_SERVICE: &str = "omy-feishu-sessions";

/// 配置与缓存的公开边界：应用、账号、根目录共同隔离内容空间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub app_id: String,
    pub account_id: String,
    pub root_folder: String,
}

impl From<omy_config::FeishuPlace> for Identity {
    fn from(p: omy_config::FeishuPlace) -> Self { Self { app_id:p.app_id, account_id:p.account_id, root_folder:p.root_folder } }
}
impl From<Identity> for omy_config::FeishuPlace {
    fn from(p: Identity) -> Self { Self { app_id:p.app_id, account_id:p.account_id, root_folder:p.root_folder } }
}

#[derive(Serialize, Deserialize)]
struct Record {
    version: u8,
    identity: Identity,
    app: AppCredentials,
    account: Account,
    tokens: Tokens,
    refresh_pending: bool,
}

/// 不派生 Debug；App Secret 与令牌只在加密文件和 Rust 内存中出现。
pub struct Session {
    path: PathBuf,
    identity: Identity,
    protector: Arc<dyn Protector>,
    oauth: OAuthClient,
    serial: Mutex<()>,
}
impl Session {
    /// 位置标识只参与哈希，不能被构造成磁盘路径。
    pub fn path(config: &Path, place_id: &str) -> Result<PathBuf> {
        let absolute = if config.is_absolute() { config.to_owned() } else { std::env::current_dir()?.join(config) };
        let parent = absolute.parent().ok_or_else(protocol)?;
        std::fs::create_dir_all(parent)?;
        let config = parent.canonicalize()?.join(absolute.file_name().ok_or_else(protocol)?);
        let config_text = config.to_string_lossy().into_owned();
        #[cfg(windows)]
        let config_text = config_text.to_lowercase();
        let key = digest(format!("{config_text}\0{place_id}").as_bytes());
        Ok(parent.join("feishu-sessions").join(format!("{key}.json")))
    }

    pub fn new(path: PathBuf, identity: Identity, protector: Arc<dyn Protector>, oauth: OAuthClient) -> Self {
        Self { path, identity, protector, oauth, serial: Mutex::new(()) }
    }

    /// 已完成授权时才替换旧登录态；失败不创建明文回退。
    pub async fn save_authorized(&self, app: AppCredentials, account: Account, tokens: Tokens) -> Result<()> {
        if app.app_id != self.identity.app_id || account.account_id != self.identity.account_id { return Err(Error::Conflict); }
        let _serial = self.serial.lock().await;
        let _guard = self.acquire().await?;
        let record = Record { version: 1, identity: self.identity.clone(), app, account, tokens, refresh_pending: false };
        // 显式重新授权允许重新建立该位置自己的保护密钥，不影响其它位置。
        self.write(&record, true)
    }

    /// 两个进程共享磁盘最新值，内存旧快照不能重用被其它进程消费的 refresh_token。
    pub async fn tokens(&self) -> Result<Tokens> {
        let _serial = self.serial.lock().await;
        let _guard = self.acquire().await?;
        let mut record = self.read()?;
        if record.refresh_pending { return Err(Error::Uncertain("feishu_refresh")); }
        if record.tokens.usable() { return Ok(record.tokens.clone()); }
        if record.tokens.refresh_token.is_none() || !record.tokens.refresh_expires_at.is_some_and(|n| n > super::auth::now()) {
            return Err(Error::Unauthorized);
        }
        record.refresh_pending = true;
        self.write(&record, false)?;
        let tokens = self.oauth.refresh(&record.app, &record.tokens).await
            // 网络返回不明确不能被通用重试重放；pending 存档保留重新授权指引。
            .map_err(|_| Error::Uncertain("feishu_refresh"))?;
        record.tokens = tokens;
        record.refresh_pending = false;
        self.write(&record, false).map_err(|_| Error::Uncertain("feishu_refresh_save"))?;
        Ok(record.tokens.clone())
    }

    /// 重新授权复用机器保护的应用凭据；只返回 Rust 层，绝不经 IPC 返回秘密。
    pub async fn app_credentials(&self) -> Result<AppCredentials> {
        let _serial = self.serial.lock().await;
        let _guard = self.acquire().await?;
        Ok(self.read()?.app)
    }
    pub fn identity(&self) -> &Identity { &self.identity }
    pub fn account(&self) -> Result<Account> { Ok(self.read()?.account) }

    pub async fn remove(&self) -> Result<()> {
        let _serial = self.serial.lock().await;
        let _guard = self.acquire().await?;
        match std::fs::remove_file(&self.path) {
            Ok(()) => {},
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
            Err(e) => return Err(e.into()),
        }
        self.protector.delete(&self.protection_id()?).map_err(|_| Error::Unauthorized)
    }

    async fn acquire(&self) -> Result<omy_config::OperationLock> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || omy_config::OperationLock::acquire(&path, Duration::from_secs(65)))
            .await.map_err(|_| protocol())?.map_err(|e| Error::Io(std::io::Error::other(e.to_string())))
    }
    fn protection_id(&self) -> Result<String> {
        let parent = self.path.parent().ok_or_else(protocol)?.canonicalize()?;
        let absolute = parent.join(self.path.file_name().ok_or_else(protocol)?).to_string_lossy().into_owned();
        #[cfg(windows)]
        let absolute = absolute.to_lowercase();
        Ok(format!("feishu-v1-{}", digest(absolute.as_bytes())))
    }
    fn read(&self) -> Result<Record> {
        let file = std::fs::File::open(&self.path)?;
        if file.metadata()?.len() > 512 * 1024 { return Err(protocol()); }
        let env: Envelope = serde_json::from_reader(std::io::Read::take(file, 512 * 1024)).map_err(|_| protocol())?;
        let key = self.protector.retrieve(&self.protection_id()?).map_err(|_| Error::Unauthorized)?;
        let bytes = omy_secret::unseal(&key, &env).map_err(|_| Error::Unauthorized)?;
        let record: Record = serde_json::from_slice(&bytes).map_err(|_| protocol())?;
        if record.version != 1 || record.identity != self.identity || record.app.app_id != self.identity.app_id
            || record.account.account_id != self.identity.account_id { return Err(Error::Conflict); }
        Ok(record)
    }
    fn write(&self, record: &Record, authorized: bool) -> Result<()> {
        std::fs::create_dir_all(self.path.parent().ok_or_else(protocol)?)?;
        let id = self.protection_id()?;
        let key = if authorized { self.protector.retrieve_or_create(&id) } else { self.protector.retrieve(&id) }.map_err(|_| Error::Unauthorized)?;
        let bytes = Zeroizing::new(serde_json::to_vec(record).map_err(|_| protocol())?);
        let env = omy_secret::seal(&key, &bytes).map_err(|_| protocol())?;
        let cipher = serde_json::to_vec(&env).map_err(|_| protocol())?;
        omy_core::fsatomic::write_atomic(&self.path, &cipher).map_err(|e| Error::Io(std::io::Error::other(e.to_string())))
    }
}
fn digest(bytes: &[u8]) -> String { omy_core::util::blake2b_256(bytes).iter().map(|b| format!("{b:02x}")).collect() }
