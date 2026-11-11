//! GUI 与 CLI 共用的文件密钥管理：公开公钥、机器保护的私钥与密码加密备份。
//!
//! 私钥不经 IPC 返回，不用明文配置兜底。持久化条目仍受 Config 的跨进程锁保护，
//! 与设置页并发保存时不会互相覆盖；备份可跨机器导入，不依赖原设备凭据库。

use std::path::{Path, PathBuf};
use omy_config::{Config, SavedFileKey};
use omy_core::asymmetric::{PrivateKey, PublicKey};
use zeroize::Zeroizing;
use crate::{Envelope, Protector};

/// 文件密钥操作失败原因，界面按 code 翻译，不暴露秘密。
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// 配置操作失败。
    #[error(transparent)]
    Config(#[from] omy_config::Error),
    /// 设备凭据保护失败。
    #[error(transparent)]
    Protection(#[from] crate::Error),
    /// 加密或密钥文本非法。
    #[error(transparent)]
    Core(#[from] omy_core::Error),
    /// 文件读写失败。
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// 不存在此密钥。
    #[error("file key not found")]
    NotFound,
    /// 公钥条目没有保存私钥。
    #[error("this entry contains only a public key")]
    PublicOnly,
    /// 不可信或被篡改的私钥条目。
    #[error("saved private key does not match the public key")]
    Mismatch,
    /// 名称为空或过长。
    #[error("key name must contain 1 to 128 characters")]
    InvalidName,
    /// 备份密码不能为空。
    #[error("backup password is required")]
    PasswordRequired,
    /// 目标存在，不允许静默覆盖。
    #[error("target already exists")]
    TargetExists,
    /// 私钥备份尺寸或元数据不合理。
    #[error("invalid private key backup")]
    InvalidBackup,
}

impl Error {
    /// 稳定的前端错误键，不返回私钥或密码。
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NotFound => "file_key_not_found",
            Self::PublicOnly => "file_key_public_only",
            Self::Mismatch | Self::InvalidBackup => "file_key_invalid_backup",
            Self::InvalidName => "file_key_name_required",
            Self::PasswordRequired => "password_required",
            Self::TargetExists => "target_exists",
            Self::Protection(_) => "file_key_protection_failed",
            Self::Config(_) | Self::Io(_) => "io_error",
            Self::Core(omy_core::Error::NoMatchingSlot) => "wrong_password",
            Self::Core(_) => "file_key_invalid",
        }
    }
}

/// 文件密钥操作的结果。
pub type Result<T> = std::result::Result<T, Error>;

/// 给 GUI／CLI 的公开清单，没有私钥或私钥信封。
#[derive(Debug, Clone, serde::Serialize)]
pub struct KeyInfo {
    /// 公钥指纹（稳定条目标识）。
    pub id: String,
    /// 用户起的名字。
    pub name: String,
    /// 可分享的公钥文本。
    pub public_key: String,
    /// 是否保存了机器保护的私钥。
    pub has_private_key: bool,
}

/// 绑定配置路径的密钥清单；真实保护后端由两端共用，不缓存私钥。
pub struct KeyBook { path: PathBuf }
impl KeyBook {
    /// 使用指定配置，CLI 的 --config 与默认 GUI 路径均可复用。
    pub fn at(path: PathBuf) -> Self { Self { path } }

    /// 应用默认配置位置。
    pub fn default_location() -> Result<Self> {
        Ok(Self::at(omy_config::config_path().ok_or(omy_config::Error::NoPath)?))
    }

    fn config(&self) -> Result<Config> {
        match Config::load_from(&self.path) {
            Ok(c) => Ok(c),
            Err(omy_config::Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// 公钥清单。保存任意多个条目，八个只限制单对象授权。
    pub fn list(&self) -> Result<Vec<KeyInfo>> {
        self.config()?.file_keys.iter().map(info).collect()
    }

    /// 配置路径隔离系统保护密钥；不同 --config 的写锁不共用，不能再
    /// 共用同一个首次创建标识，否则两份配置会互相覆盖保护密钥。
    fn protection_id(&self) -> Result<String> {
        let absolute = if self.path.is_absolute() { self.path.clone() } else { std::env::current_dir()?.join(&self.path) };
        let parent = absolute.parent().ok_or(Error::Mismatch)?.canonicalize()?;
        let path = parent.join(absolute.file_name().ok_or(Error::Mismatch)?).to_string_lossy().into_owned();
        #[cfg(target_os = "windows")]
        let path = path.to_lowercase();
        Ok(format!("omy-file-key-v1-{}", hex::encode(omy_core::util::blake2b_256(path.as_bytes()))))
    }

    /// 按稳定条目标识读取公钥，校验配置里的指纹与文本一致。
    pub fn public_key(&self, id: &str) -> Result<PublicKey> {
        let entry = self.entry(id)?;
        checked_public(&entry)
    }

    fn entry(&self, id: &str) -> Result<SavedFileKey> {
        self.config()?.file_keys.into_iter().find(|key| key.id == id).ok_or(Error::NotFound)
    }

    /// 生成密钥对并加密保存，返回值只含公钥。
    pub fn generate(&self, name: &str, protector: &dyn Protector) -> Result<KeyInfo> {
        let private = PrivateKey::generate();
        self.save_private(name, &private, protector)
    }

    /// 保存公开公钥；已存在私钥时只改显示名，绝不降级为仅公钥。
    pub fn import_public(&self, name: &str, text: &str) -> Result<KeyInfo> {
        validate_name(name)?;
        let public = PublicKey::from_text(text)?;
        let id = public.fingerprint();
        Config::update_at(&self.path, |config| -> Result<()> {
            match config.file_keys.iter_mut().find(|key| key.id == id) {
                Some(key) => { checked_public(key)?; key.name = name.trim().to_owned(); }
                None => config.file_keys.push(SavedFileKey { id: id.clone(), name: name.trim().to_owned(), public_key: public.to_text(), private_secret: None }),
            }
            Ok(())
        })?;
        info(&self.entry(&id)?)
    }

    /// 用系统凭据保护加密私钥文本，失败即不写入，不退为明文保存。
    pub fn save_private(&self, name: &str, private: &PrivateKey, protector: &dyn Protector) -> Result<KeyInfo> {
        validate_name(name)?;
        let public = private.public_key()?;
        let id = public.fingerprint();
        Config::update_at(&self.path, |config| -> Result<()> {
            // 首次创建保护密钥也在共享锁内：两进程各造一把再写配置，会让
            // 先保存的私钥在后一把覆盖系统记录后永久打不开。
            let protection_id = self.protection_id()?;
            let protection = if config.file_keys.iter().any(|key| key.private_secret.is_some()) {
                // 已有私钥时保护密钥丢失必须失败，重建会让旧私钥全体失效。
                protector.retrieve(&protection_id)?
            } else { protector.retrieve_or_create(&protection_id)? };
            let text = private.to_text();
            let env = crate::seal(&protection, text.as_bytes())?;
            let secret = serde_json::to_string(&env).map_err(|_| Error::Mismatch)?;
            let record = SavedFileKey { id: id.clone(), name: name.trim().to_owned(), public_key: public.to_text(), private_secret: Some(secret) };
            match config.file_keys.iter_mut().find(|key| key.id == id) {
                Some(key) => { checked_public(key)?; *key = record; }
                None => config.file_keys.push(record),
            }
            Ok(())
        })?;
        info(&self.entry(&id)?)
    }

    /// 解出机器保护的私钥，只有 Rust 调用方拿到；对应对象需用完即清零。
    pub fn unlock(&self, id: &str, protector: &dyn Protector) -> Result<PrivateKey> {
        let entry = self.entry(id)?;
        let public = checked_public(&entry)?;
        let secret = entry.private_secret.as_deref().ok_or(Error::PublicOnly)?;
        let env: Envelope = serde_json::from_str(secret).map_err(|_| Error::Mismatch)?;
        let protection = protector.retrieve(&self.protection_id()?)?;
        let bytes = crate::unseal(&protection, &env)?;
        let text = std::str::from_utf8(&bytes).map_err(|_| Error::Mismatch)?;
        let private = PrivateKey::from_text(text)?;
        if private.public_key()? != public { return Err(Error::Mismatch); }
        Ok(private)
    }

    /// 从本机清单移除。不会修改既有文件访问；要先保存私钥备份。
    pub fn remove(&self, id: &str) -> Result<()> {
        Config::update_at(&self.path, |config| -> Result<()> {
            if !config.file_keys.iter().any(|key| key.id == id) { return Err(Error::NotFound); }
            config.file_keys.retain(|key| key.id != id);
            Ok(())
        })
    }

    /// 保存密码加密私钥备份 .omykey，不允许无密码或覆盖已有文件。
    pub fn export_private(&self, id: &str, path: &Path, password: &[u8], protector: &dyn Protector) -> Result<()> {
        if password.is_empty() { return Err(Error::PasswordRequired); }
        if path.exists() { return Err(Error::TargetExists); }
        let private = self.unlock(id, protector)?;
        let text = private.to_text();
        let salt = omy_core::util::random_16();
        let params = omy_core::crypto::Argon2Params::INTERACTIVE;
        let kek = omy_core::crypto::Kek::from_password(password, &salt, params)?;
        let options = omy_core::file::EncryptOptions { filename: Some("omy-private-key-v1".into()), argon2: params, compress: false, ..Default::default() };
        let backup = omy_core::file::encrypt(text.as_bytes(), &[kek], &salt, &options, &omy_core::file::RandomMaterial::generate())?;
        // 备份含私钥，目标只能新建；竞争创建也不能覆盖用户文件。
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
        use std::io::Write as _;
        file.write_all(&backup.bytes)?;
        file.sync_all()?;
        Ok(())
    }

    /// 导入密码加密私钥备份；不会接受普通加密文件冒充密钥备份。
    pub fn import_private(&self, name: &str, path: &Path, password: &[u8], protector: &dyn Protector) -> Result<KeyInfo> {
        if password.is_empty() { return Err(Error::PasswordRequired); }
        validate_name(name)?;
        let mut file = std::fs::File::open(path)?;
        if file.metadata()?.len() > 16 * 1024 { return Err(Error::InvalidBackup); }
        use std::io::Read as _;
        let mut data = Vec::new();
        file.by_ref().take(16 * 1024 + 1).read_to_end(&mut data)?;
        if data.len() > 16 * 1024 { return Err(Error::InvalidBackup); }
        let header = omy_core::file::peek_header(&data)?;
        // 备份固定生产参数；不让不可信 header 指定数 GiB Argon2 资源。
        if header.argon2_params() != omy_core::crypto::Argon2Params::INTERACTIVE || header.plaintext_size > 128 {
            return Err(Error::InvalidBackup);
        }
        let opened = omy_core::file::open_with_password(&data, password)?;
        if opened.is_container() || opened.filename()? != "omy-private-key-v1" { return Err(Error::InvalidBackup); }
        let plain = Zeroizing::new(opened.decrypt_all(&data)?);
        let private = PrivateKey::from_text(std::str::from_utf8(&plain).map_err(|_| Error::InvalidBackup)?)?;
        self.save_private(name, &private, protector)
    }
}

fn validate_name(name: &str) -> Result<()> {
    if name.trim().is_empty() || name.chars().count() > 128 { return Err(Error::InvalidName); }
    Ok(())
}
fn checked_public(entry: &SavedFileKey) -> Result<PublicKey> {
    let public = PublicKey::from_text(&entry.public_key)?;
    if public.fingerprint() != entry.id { return Err(Error::Mismatch); }
    Ok(public)
}
fn info(entry: &SavedFileKey) -> Result<KeyInfo> {
    checked_public(entry)?;
    Ok(KeyInfo { id: entry.id.clone(), name: entry.name.clone(), public_key: entry.public_key.clone(), has_private_key: entry.private_secret.is_some() })
}

/// 文件私钥保护的唯一系统后端选择器，两端不要各实现一份兜底。
pub fn protector() -> crate::Result<Box<dyn Protector>> { crate::default_protector("omy-file-keys") }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::MemProtector;

    struct Sandbox(PathBuf);
    impl Sandbox {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("omy-file-key-test-{}", hex::encode(omy_core::util::random_16())));
            std::fs::create_dir(&path).expect("独立临时目录");
            Self(path)
        }
        fn book(&self) -> KeyBook { KeyBook::at(self.0.join("config.toml")) }
    }
    impl Drop for Sandbox { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    #[test]
    fn private_never_leaks_and_public_import_keeps_private() {
        let dir = Sandbox::new();
        let book = dir.book();
        let p = MemProtector::default();
        let private = PrivateKey::generate();
        let key = book.save_private("本机", &private, &p).expect("保存");
        let disk = std::fs::read_to_string(&book.path).expect("磁盘配置");
        assert!(!disk.contains(private.to_text().as_str()), "否则明文私钥泄露进配置");
        let listed = serde_json::to_string(&book.list().expect("清单")).expect("序列化");
        assert!(!listed.contains("private_secret"), "否则 IPC 会传出私钥信封");
        book.import_public("改名", &key.public_key).expect("重复导入公钥");
        assert_eq!(book.unlock(&key.id, &p).expect("原私钥仍在").public_key().expect("公钥"), private.public_key().expect("公钥"), "否则导入公开信息会丢失私钥");
        for i in 0..10 { book.generate(&format!("密钥 {i}"), &p).expect("超过八对仍可保存"); }
        assert_eq!(book.list().expect("清单").len(), 11, "八只限制对象访问，不得限制保管库");
    }

    #[test]
    fn corruption_and_missing_protection_fail_closed() {
        let dir = Sandbox::new();
        let book = dir.book();
        let p = MemProtector::default();
        let key = book.generate("私钥", &p).expect("生成");
        let before = std::fs::read(&book.path).expect("配置快照");
        assert!(book.generate("保护丢失", &MemProtector::default()).is_err(), "已有私钥的保护密钥丢失不能静默重建");
        assert_eq!(std::fs::read(&book.path).expect("配置仍在"), before, "保护失败不得改坏已有记录");
        assert!(book.unlock(&key.id, &MemProtector::default()).is_err(), "否则换保护密钥会被当成有效私钥");
        Config::update_at(&book.path, |config| -> Result<()> {
            config.file_keys.first_mut().expect("条目").private_secret = Some("invalid-envelope".into()); Ok(())
        }).expect("注入坏信封");
        assert!(book.unlock(&key.id, &p).is_err(), "损坏信封必须拒绝而非生成替代私钥");
        Config::update_at(&book.path, |config| -> Result<()> {
            config.file_keys.first_mut().expect("条目").public_key = PrivateKey::generate().public_key()?.to_text(); Ok(())
        }).expect("替换公钥");
        assert!(book.list().is_err(), "否则被替换的公钥指纹在界面显示为合法");
        let only = book.import_public("仅公钥", &PrivateKey::generate().public_key().expect("公钥").to_text()).expect("公钥条目");
        assert!(matches!(book.unlock(&only.id, &p), Err(Error::PublicOnly)), "只有公钥不应能制造私钥");
    }

    #[test]
    fn backup_is_portable_password_protected_and_never_overwrites() {
        let dir = Sandbox::new();
        let book = dir.book();
        let p = MemProtector::default();
        let key = book.generate("原机", &p).expect("生成");
        let backup = dir.0.join("key.omykey");
        book.export_private(&key.id, &backup, b"backup-password", &p).expect("备份");
        let original = std::fs::read(&backup).expect("读备份");
        assert!(matches!(book.export_private(&key.id, &backup, b"different", &p), Err(Error::TargetExists)), "否则备份可被静默覆盖");
        assert_eq!(std::fs::read(&backup).expect("仍在"), original, "拒绝覆盖后原备份必须不变");
        let other = KeyBook::at(dir.0.join("other.toml"));
        let other_p = MemProtector::default();
        assert!(other.import_private("另一台", &backup, b"wrong", &other_p).is_err(), "错误密码不能保存伪私钥");
        let imported = other.import_private("另一台", &backup, b"backup-password", &other_p).expect("跨设备导入");
        assert_eq!(other.unlock(&imported.id, &other_p).expect("另一台解锁").public_key().expect("公钥"), book.public_key(&key.id).expect("原公钥"), "否则备份不能迁移身份");
        assert!(matches!(book.export_private(&key.id, &dir.0.join("empty.omykey"), b"", &p), Err(Error::PasswordRequired)), "不允许明文备份");
        let ordinary = dir.0.join("ordinary.omy");
        let salt = omy_core::util::random_16();
        let kek = omy_core::crypto::Kek::from_password(b"backup-password", &salt, omy_core::crypto::Argon2Params::INTERACTIVE).expect("派生");
        let fake = omy_core::file::encrypt(b"not a key", &[kek], &salt, &Default::default(), &omy_core::file::RandomMaterial::generate()).expect("普通密文");
        std::fs::write(&ordinary, fake.bytes).expect("落盘");
        assert!(other.import_private("假备份", &ordinary, b"backup-password", &other_p).is_err(), "普通密文不能冒充私钥备份");
    }

    #[test]
    fn concurrent_first_save_keeps_all_keys_and_existing_config() {
        let dir = Sandbox::new();
        let p = MemProtector::default();
        let path = dir.book().path;
        Config::update_at(&path, |c| -> Result<()> { c.ui.language = "en".into(); Ok(()) }).expect("已有设置");
        let gate = std::sync::Barrier::new(4);
        let ids = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4).map(|i| {
                let path = &path; let p = &p; let gate = &gate;
                scope.spawn(move || { gate.wait(); KeyBook::at(path.clone()).generate(&format!("并发 {i}"), p).expect("并发保存").id })
            }).collect();
            handles.into_iter().map(|h| h.join().expect("线程")).collect::<Vec<_>>()
        });
        let book = KeyBook::at(path);
        assert_eq!(book.list().expect("清单").len(), 4, "否则 GUI 与 CLI 并发保存会丢更新");
        for id in ids { assert!(book.unlock(&id, &p).is_ok(), "否则首建竞争会覆盖保护密钥"); }
        assert_eq!(book.config().expect("配置").ui.language, "en", "密钥操作不得重置现有设置");
    }
}
