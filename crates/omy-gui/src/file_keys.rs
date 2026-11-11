//! 文件密钥的 GUI 外壳，持久化与备份都在 omy-secret 共用，私钥不返回 WebView。

use crate::commands::{CmdError, CmdResult, Shared};
use omy_secret::file_keys::{KeyBook, KeyInfo};
use std::path::PathBuf;
use tauri::State;
use zeroize::Zeroize as _;

fn error(e: omy_secret::file_keys::Error) -> CmdError { CmdError::code(e.code()) }

/// 前端可见清单只有公钥、名字和私钥是否已装入会话。
#[derive(serde::Serialize)]
pub struct FileKeyInfo {
    #[serde(flatten)]
    pub key: KeyInfo,
    pub unlocked: bool,
}

#[tauri::command]
pub fn file_key_list(state: State<'_, Shared>) -> CmdResult<Vec<FileKeyInfo>> {
    let unlocked = state.with_session(|s| s.private_keys().into_iter().filter_map(|(_, k)| k.public_key().ok()).collect::<Vec<_>>()).unwrap_or_default();
    KeyBook::default_location().map_err(error)?.list().map_err(error)?.into_iter().map(|key| {
        let public = omy_core::asymmetric::PublicKey::from_text(&key.public_key).map_err(|_| CmdError::code("file_key_invalid"))?;
        Ok(FileKeyInfo { key, unlocked: unlocked.contains(&public) })
    }).collect()
}

/// 修改或备份请求，密码析构清零，不派生 Debug。
#[derive(serde::Deserialize)]
pub struct FileKeyRequest {
    pub action: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub public_key: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub password: String,
}
impl Drop for FileKeyRequest { fn drop(&mut self) { self.password.zeroize(); } }

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn file_key_manage(
    app: tauri::AppHandle, state: State<'_, Shared>, req: FileKeyRequest,
    devices: State<'_, crate::device_cmds::SharedDevices>,
    remote: State<'_, std::sync::Arc<crate::remote::RemoteSession>>,
    place_files: State<'_, std::sync::Arc<crate::place_files::PlaceFiles>>,
    place_thumbs: State<'_, std::sync::Arc<crate::place_files::PlaceThumbs>>,
    place_containers: State<'_, std::sync::Arc<crate::place_files::PlaceContainers>>,
    places: State<'_, std::sync::Arc<crate::places::PlaceRegistry>>,
    vreg: State<'_, std::sync::Arc<crate::virtual_place::VirtualRegistry>>,
    password_managers: State<'_, std::sync::Arc<crate::password_manager::PasswordManagerState>>,
    external_edits: State<'_, std::sync::Arc<crate::external_edit::ExternalEdits>>,
    feishu_login: State<'_, crate::feishu_cmds::SharedLogin>,
) -> CmdResult<Option<KeyInfo>> {
    let shared: Shared = std::sync::Arc::clone(&state);
    // 所有锁定都走现有完整后端收尾，含外部编辑明文授权。不能靠 Vue
    // 记得先调 lock，否则直接 IPC 调用就能留下活着的云盘／预览句柄。
    if req.action == "lock" || req.action == "remove" {
        crate::commands::lock(app, state, devices, remote, place_files, place_thumbs, place_containers, places, vreg, password_managers, external_edits, feishu_login).await?;
    }
    tauri::async_runtime::spawn_blocking(move || {
        let book = KeyBook::default_location().map_err(error)?;
        match req.action.as_str() {
            "generate" => {
                let protector = omy_secret::file_keys::protector().map_err(|_| CmdError::code("file_key_protection_failed"))?;
                book.generate(&req.name, &*protector).map(Some).map_err(error)
            }
            "import_public" => book.import_public(&req.name, &req.public_key).map(Some).map_err(error),
            "import_private" => {
                let protector = omy_secret::file_keys::protector().map_err(|_| CmdError::code("file_key_protection_failed"))?;
                book.import_private(&req.name, &PathBuf::from(&req.path), req.password.as_bytes(), &*protector).map(Some).map_err(error)
            }
            "export_private" => {
                let protector = omy_secret::file_keys::protector().map_err(|_| CmdError::code("file_key_protection_failed"))?;
                book.export_private(&req.id, &PathBuf::from(&req.path), req.password.as_bytes(), &*protector).map_err(error)?;
                Ok(None)
            }
            "unlock" => {
                let protector = omy_secret::file_keys::protector().map_err(|_| CmdError::code("file_key_protection_failed"))?;
                let private = book.unlock(&req.id, &*protector).map_err(error)?;
                shared.with_session(|s| s.add_private_key(&req.id, private)).ok_or_else(|| CmdError::code("internal"))?
                    .map_err(|_| CmdError::code("file_key_invalid"))?;
                Ok(None)
            }
            "lock" | "remove" => {
                if req.action == "remove" { book.remove(&req.id).map_err(error)?; }
                Ok(None)
            }
            _ => Err(CmdError::code("file_key_invalid")),
        }
    }).await.map_err(|_| CmdError::code("internal"))?
}

/// 原生备份选择器，不暴露任意路径读写的通用接口。
#[tauri::command]
pub async fn file_key_pick_backup(app: tauri::AppHandle, save: bool, title: String) -> CmdResult<Option<String>> {
    use tauri_plugin_dialog::DialogExt as _;
    let (tx, rx) = std::sync::mpsc::channel();
    let dialog = app.dialog().file().set_title(&title).add_filter("omy key backup", &["omykey"]);
    if save {
        dialog.set_file_name("private-key.omykey").save_file(move |picked| { let _ = tx.send(picked); });
    } else {
        dialog.pick_file(move |picked| { let _ = tx.send(picked); });
    }
    let picked = tauri::async_runtime::spawn_blocking(move || rx.recv().ok().flatten()).await.map_err(|_| CmdError::code("internal"))?;
    Ok(picked.map(|p| p.to_string()))
}

/// 对象访问清单只在会话已能打开目标以后返回。
#[derive(serde::Deserialize)]
pub struct AccessRequest {
    pub path: String,
    #[serde(default)]
    pub public_keys: Vec<String>,
}

#[tauri::command]
pub async fn file_key_access(state: State<'_, Shared>, req: AccessRequest, write: bool) -> CmdResult<Vec<String>> {
    let shared: Shared = std::sync::Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let path = PathBuf::from(&req.path);
        let (salt, cipher, argon2, current) = if path.is_dir() {
            let blob = std::fs::read(path.join(omy_core::dirsidecar::KEYS_SIDECAR)).map_err(|_| CmdError::code("io_error"))?;
            let fallback = omy_core::tree::find_any_file(&path).and_then(|p| omy_core::scan::read_header_area(&p).ok()).and_then(|h| omy_core::file::peek_header(&h).ok());
            let (dk, cipher) = shared.open_directory(&blob, fallback.as_ref()).map_err(|_| CmdError::code("locked"))?;
            let (salt, argon2) = if blob.get(8) == Some(&omy_core::dirsidecar::SIDECAR_VERSION_PUBLIC) {
                let p = omy_core::dirsidecar::public_sidecar_params(&blob).map_err(|_| CmdError::code("corrupted"))?;
                (p.vault_salt, p.argon2)
            } else {
                let h = fallback.ok_or_else(|| CmdError::code("not_encrypted_tree"))?;
                (h.vault_salt, h.argon2_params())
            };
            let current = omy_core::dirsidecar::sidecar_public_keys(&blob, &dk).map_err(|_| CmdError::code("corrupted"))?;
            (salt, cipher, argon2, current)
        } else {
            let head = omy_core::scan::read_header_area(&path).map_err(|_| CmdError::code("io_error"))?;
            let opened = shared.open_file(&head).map_err(|_| CmdError::code("locked"))?;
            let current = opened.public_keys().map_err(|_| CmdError::code("corrupted"))?;
            (opened.header.vault_salt, opened.header.cipher_id, opened.header.argon2_params(), current)
        };
        if !write { return Ok(current.iter().map(|k| k.to_text()).collect()); }
        let public = req.public_keys.iter().map(|s| omy_core::asymmetric::PublicKey::from_text(s)).collect::<Result<Vec<_>, _>>().map_err(|_| CmdError::code("file_key_invalid"))?;
        let (keks, private) = shared.with_session(|s| {
            let keks: Vec<_> = s.all_for(&salt).into_iter().map(|c| c.kek).collect();
            let private: Vec<_> = s.private_keys().into_iter().map(|(_, k)| k).collect();
            (keks, private)
        }).ok_or_else(|| CmdError::code("locked"))?;
        if path.is_dir() {
            let report = omy_core::tree::rewrite_tree_public_keys(&path, &keks, &private, &public, &salt, cipher, argon2).map_err(|_| CmdError::code("file_key_access_failed"))?;
            if !report.is_complete() { return Err(CmdError::with("tree_partial_failure", serde_json::json!({ "failed": report.failed.len(), "changed": report.changed, "files": report.failed }))); }
        } else {
            omy_core::file::rewrite_key_access_file(&path, &keks, &private, &public).map_err(|_| CmdError::code("file_key_access_failed"))?;
        }
        Ok(public.iter().map(|k| k.to_text()).collect())
    }).await.map_err(|_| CmdError::code("internal"))?
}
