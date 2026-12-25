//! WebDAV 文件的外部只读/编辑会话。
//!
//! 外部打开必须把明文落进应用私有目录，这是一条显式例外：只有用户主动选择
//! “只读打开”或“可编辑打开”才创建；可编辑会额外持久化远端版本基线与本地指纹。Android 的
//! FileProvider 只暴露这个目录；FileObserver 只写脏标记，真正同步始终由 Rust
//! 定时器串行完成。

use crate::commands::{CmdError, CmdResult, Shared};
use crate::places::PlaceRegistry;
use omy_core::crypto::Kek;
use omy_remote::RemoteStore as _;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::Emitter as _;

const STATE_VERSION: u32 = 1;
const SYNC_EVENT: &str = "external-edit://sync";

#[derive(Debug, Clone)]
struct Roots {
    files: PathBuf,
    state: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Session {
    version: u32,
    id: String,
    place_id: String,
    remote_path: String,
    display_name: String,
    mime: String,
    encrypted: bool,
    editable: bool,
    remote_size: u64,
    revision: String,
    local_file: String,
    source_file: Option<String>,
    #[serde(default)]
    pending_file: Option<String>,
    #[serde(default)]
    pending_fingerprint: Option<String>,
    synced_fingerprint: String,
    dirty: bool,
    conflict: bool,
    /// 用户选了「用我的覆盖」时，他同意盖掉的那份远端内容的指纹。
    ///
    /// 记内容而不是一个「强制覆盖」开关：开关打开到真正上传之间，远端可能又变了，
    /// 而用户同意盖掉的只是他当时知道的那一份。
    #[serde(default)]
    accepted_remote: Option<String>,
    /// 上一次上传开始了但不知道有没有传完。
    #[serde(default)]
    uploading: bool,
    last_error: Option<String>,
    updated_at: u64,
}

impl Session {
    /// 这份远端内容可不可以覆盖：是我们上次同步的那份、用户已经同意盖掉的那份，
    /// 或者我们自己上次传到一半留下的。`upload` 是正要上传的内容。
    fn may_replace(&self, remote: Option<&[u8]>, upload: &[u8]) -> bool {
        // 有的服务端收多少写多少，断网后远端就剩前半截。不认出来的话会报成
        // 「被别人改过」，而用户选「用远端的」就真的只剩半个文件了
        if self.uploading && remote.is_some_and(|r| upload.starts_with(r)) {
            return true;
        }
        let now = remote_fingerprint(remote);
        // 加密文件要拿密文比：synced_fingerprint 记的是解密后内容的指纹
        let synced = match (&self.source_file, self.encrypted) {
            (Some(source), true) => fingerprint_file(Path::new(source)).ok(),
            _ => Some(self.synced_fingerprint.clone()),
        };
        synced.as_ref() == Some(&now) || self.accepted_remote.as_ref() == Some(&now)
    }

    /// 删掉这个会话落在私有目录里的所有文件。
    fn remove_files(&self) {
        let local = PathBuf::from(&self.local_file);
        let _ = std::fs::remove_file(dirty_marker(&local));
        for file in self.source_file.iter().chain(&self.pending_file) {
            let _ = std::fs::remove_file(file);
        }
        let _ = std::fs::remove_file(&local);
        // 会话目录（files/<id>/）此时应已为空；非空说明还有别的东西，不硬删
        if let Some(dir) = local.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// 远端内容的指纹；文件已经不在了也要有一个能记住的值。
fn remote_fingerprint(remote: Option<&[u8]>) -> String {
    remote.map_or_else(|| String::from("missing"), fingerprint_bytes)
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    sessions: Vec<Session>,
}

/// 外部编辑状态管理器。
pub struct ExternalEdits {
    roots: Mutex<Option<Roots>>,
    sessions: Mutex<BTreeMap<String, Session>>,
    syncing: AtomicBool,
}

impl ExternalEdits {
    #[must_use]
    pub fn new() -> Self {
        Self {
            roots: Mutex::new(None),
            sessions: Mutex::new(BTreeMap::new()),
            syncing: AtomicBool::new(false),
        }
    }

    /// 用 Tauri 解析出的应用私有目录初始化，并恢复上次会话。
    #[cfg(target_os = "android")]
    pub fn configure(&self, root: PathBuf) -> std::io::Result<()> {
        let roots = Roots {
            files: root.join("files"),
            state: root.join("state.json"),
        };
        std::fs::create_dir_all(&roots.files)?;
        if let Some(parent) = roots.state.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let loaded = load_state(&roots.state).unwrap_or_default();
        let map = loaded
            .sessions
            .into_iter()
            .filter(|s| s.version == STATE_VERSION)
            .map(|s| (s.id.clone(), s))
            .collect();
        if let Ok(mut g) = self.sessions.lock() {
            *g = map;
        }
        if let Ok(mut g) = self.roots.lock() {
            *g = Some(roots);
        }
        self.detect_changes();
        // 上次运行没锁定就被杀掉时，加密文件的明文副本还留在私有目录里。
        // 重启后会话密钥已经没了，这些副本本该随上次锁定一起清掉
        self.purge_encrypted_plaintext();
        Ok(())
    }

    /// 用指定目录初始化（测试用；正式入口是 Android 上的 `configure`）。
    #[cfg(test)]
    fn with_root(root: &Path) -> Self {
        let me = Self::new();
        if let Ok(mut g) = me.roots.lock() {
            *g = Some(Roots { files: root.join("files"), state: root.join("state.json") });
        }
        me
    }

    /// 删掉加密文件的明文工作副本（锁定时、启动时调用）。返回清掉的会话数。
    ///
    /// 外部打开加密文件时，明文落进应用私有目录是一条显式例外；锁定的语义是
    /// 「从现在起什么都看不到」，原来锁定只撤销了 FileProvider 授权，明文副本
    /// 与 `source.omy` 一直留在磁盘上，只读打开的还会被下次直接复用。
    ///
    /// 有未同步改动（dirty / 冲突 / 待上传）的会话**保留**：删掉就是丢掉用户
    /// 在外部应用里做的修改。它们要等下次解锁后同步，同步成功后会被下一次
    /// 锁定清掉。这里不做安全擦除（覆写），项目不承诺抗取证（见 README）。
    pub fn purge_encrypted_plaintext(&self) -> usize {
        self.detect_changes();
        let victims: Vec<Session> = self
            .snapshot()
            .into_iter()
            .filter(|s| s.encrypted && !s.dirty && !s.conflict && s.pending_file.is_none())
            .collect();
        if victims.is_empty() {
            return 0;
        }
        for s in &victims {
            s.remove_files();
        }
        if let Ok(mut map) = self.sessions.lock() {
            for s in &victims {
                map.remove(&s.id);
            }
        }
        let _ = self.persist();
        victims.len()
    }

    fn roots(&self) -> Result<Roots, CmdError> {
        self.roots
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| CmdError::code("external_edit_unavailable"))
    }

    fn persist(&self) -> Result<(), CmdError> {
        let roots = self.roots()?;
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| CmdError::code("internal"))?
            .values()
            .cloned()
            .collect();
        let bytes = serde_json::to_vec_pretty(&Stored { sessions })
            .map_err(|_| CmdError::code("external_edit_state_failed"))?;
        omy_core::fsatomic::write_atomic(&roots.state, &bytes)
            .map_err(|_| CmdError::code("external_edit_state_failed"))
    }

    /// 比对文件指纹与 FileObserver 脏标记。启动和回前台都会调用。
    pub fn detect_changes(&self) {
        let mut changed = false;
        if let Ok(mut sessions) = self.sessions.lock() {
            for s in sessions.values_mut() {
                if !s.editable {
                    continue;
                }
                let path = PathBuf::from(&s.local_file);
                let marker = dirty_marker(&path);
                let fingerprint = fingerprint_file(&path).ok();
                if marker.exists()
                    || fingerprint
                        .as_deref()
                        .is_some_and(|f| f != s.synced_fingerprint)
                {
                    s.dirty = true;
                    s.updated_at = now_secs();
                    changed = true;
                }
            }
        }
        if changed {
            let _ = self.persist();
        }
    }

    fn upsert(&self, session: Session) -> Result<(), CmdError> {
        let id = session.id.clone();
        let previous = self
            .sessions
            .lock()
            .map_err(|_| CmdError::code("internal"))?
            .insert(id.clone(), session);
        if let Err(error) = self.persist() {
            if let Ok(mut sessions) = self.sessions.lock() {
                if let Some(previous) = previous {
                    sessions.insert(id, previous);
                } else {
                    sessions.remove(&id);
                }
            }
            return Err(error);
        }
        Ok(())
    }

    fn snapshot(&self) -> Vec<Session> {
        self.sessions
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default()
    }

    fn update(&self, session: Session) -> Result<(), CmdError> {
        self.upsert(session)
    }

    /// 放弃一个会话：连同本地改过的内容一起删掉。
    fn discard(&self, session: &Session) -> Result<(), CmdError> {
        // 先删文件再删记录：反过来若中途被结束，明文副本留在磁盘上，
        // 却没有任何记录指向它，锁定和清理都找不到
        session.remove_files();
        self.sessions.lock().map_err(|_| CmdError::code("internal"))?.remove(&session.id);
        self.persist()
    }

    /// 占住同步。同一个会话不能一边上传一边改状态。
    fn try_begin(&self) -> Option<SyncGuard<'_>> {
        (!self.syncing.swap(true, Ordering::AcqRel)).then_some(SyncGuard(&self.syncing))
    }
}

/// 析构时放开。放在析构里而不是函数末尾：中途返回或任务被取消时若不放开，
/// 之后所有的同步都会直接跳过，用户的修改再也传不上去。
struct SyncGuard<'a>(&'a AtomicBool);

impl Drop for SyncGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Default for ExternalEdits {
    fn default() -> Self {
        Self::new()
    }
}

/// 前端发起的外部打开请求。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenRequest {
    pub place_id: String,
    pub path: String,
    pub name: String,
    pub mime: String,
    pub editable: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpenResult {
    pub session_id: String,
    pub editable: bool,
    pub pending_sync: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncSummary {
    pub checked: usize,
    pub synced: usize,
    pub pending: usize,
    pub conflicts: usize,
    pub failed: usize,
}

/// 下载远端文件到稳定临时路径，并交给 Android FileProvider。
#[tauri::command]
pub async fn external_edit_open(
    app: tauri::AppHandle,
    reg: tauri::State<'_, Arc<PlaceRegistry>>,
    state: tauri::State<'_, Shared>,
    edits: tauri::State<'_, Arc<ExternalEdits>>,
    req: OpenRequest,
) -> CmdResult<OpenResult> {
    let place = reg
        .get(&req.place_id)
        .ok_or_else(|| CmdError::code("remote_no_such_place"))?;
    let webdav = place
        .store
        .as_webdav()
        .ok_or_else(|| CmdError::code("external_edit_webdav_only"))?;
    if req.editable && !webdav.config().writable {
        return Err(CmdError::code("remote_readonly"));
    }

    let session_id = stable_id(&req.place_id, &req.path);
    edits.detect_changes();
    let existing = edits.snapshot().into_iter().find(|s| s.id == session_id);
    let mut encrypted = existing.as_ref().is_some_and(|s| s.encrypted);
    let pending_sync = existing.as_ref().is_some_and(|s| s.dirty || s.conflict);

    let roots = edits.roots()?;
    let safe_name = omy_core::unpack::sanitize_filename(&req.name);
    let session_dir = roots.files.join(&session_id);
    let local = existing
        .as_ref()
        .map(|s| PathBuf::from(&s.local_file))
        .unwrap_or_else(|| session_dir.join(&safe_name));
    let source = session_dir.join("source.omy");
    std::fs::create_dir_all(&session_dir)
        .map_err(|_| CmdError::code("external_edit_write_failed"))?;

    // 有未同步内容时绝不能重下远端覆盖本地；这也是进程被杀后恢复的关键。
    if !pending_sync || !local.is_file() {
        let (remote, revision) = webdav
            .read_with_revision(&req.path)
            .await
            .map_err(|e| remote_error(&e))?;
        // 先判能不能编辑，再落明文：原来这一步在写完明文之后，失败时明文副本
        // 已经在磁盘上，却没有任何会话记录它，锁定和清理都找不到它
        if req.editable && revision.is_none() {
            return Err(CmdError::code("external_edit_revision_unavailable"));
        }
        encrypted = omy_core::file::is_omy_file(&remote);
        let (remote, plaintext) = if encrypted {
            let shared: Shared = Arc::clone(&state);
            // 密文移进阻塞任务再还回来，而不是克隆一份：文件可能有几百 MB，
            // 克隆会让峰值内存多出整整一份密文
            tokio::task::spawn_blocking(move || {
                let opened = shared.open_file(&remote).map_err(|_| CmdError::code("locked"))?;
                if opened.is_container() {
                    return Err(CmdError::code("remote_container_unsupported"));
                }
                let plain = opened
                    .decrypt_all(&remote)
                    .map_err(|_| CmdError::code("decrypt_failed"))?;
                Ok((remote, plain))
            })
            .await
            .map_err(|_| CmdError::code("internal"))??
        } else {
            (Vec::new(), remote)
        };
        omy_core::fsatomic::write_atomic(&local, &plaintext)
            .map_err(|_| CmdError::code("external_edit_write_failed"))?;
        if encrypted {
            omy_core::fsatomic::write_atomic(&source, &remote)
                .map_err(|_| CmdError::code("external_edit_write_failed"))?;
        }
        let fp =
            fingerprint_file(&local).map_err(|_| CmdError::code("external_edit_write_failed"))?;
        edits.upsert(Session {
            version: STATE_VERSION,
            id: session_id.clone(),
            place_id: req.place_id.clone(),
            remote_path: req.path.clone(),
            display_name: safe_name,
            mime: req.mime.clone(),
            encrypted,
            editable: req.editable || existing.as_ref().is_some_and(|s| s.editable),
            // 未加密时密文缓冲是空的，远端大小就是明文大小
            remote_size: if encrypted { remote.len() } else { plaintext.len() } as u64,
            revision: revision.unwrap_or_default(),
            local_file: local.to_string_lossy().into_owned(),
            source_file: encrypted.then(|| source.to_string_lossy().into_owned()),
            pending_file: None,
            pending_fingerprint: None,
            synced_fingerprint: fp,
            dirty: false,
            conflict: false,
            accepted_remote: None,
            uploading: false,
            last_error: None,
            updated_at: now_secs(),
        })?;
    } else if let Some(mut session) = existing {
        session.editable |= req.editable;
        session.mime = req.mime.clone();
        session.updated_at = now_secs();
        edits.upsert(session)?;
    }

    // 普通文件允许所选应用在 Omy 退出后重新访问；加密文件暴露的是明文
    // 工作副本，只能给随接收 Activity 生命周期结束的临时权限。
    open_native(
        &app,
        &local,
        &req.mime,
        req.editable,
        explicit_grant_allowed(encrypted),
    )?;
    Ok(OpenResult {
        session_id,
        editable: req.editable,
        pending_sync,
    })
}

/// 立即检测并同步；前端回到可见态时调用，后台定时器也复用同一实现。
#[tauri::command]
pub async fn external_edit_sync_now(
    app: tauri::AppHandle,
    reg: tauri::State<'_, Arc<PlaceRegistry>>,
    state: tauri::State<'_, Shared>,
    edits: tauri::State<'_, Arc<ExternalEdits>>,
) -> CmdResult<SyncSummary> {
    Ok(sync_all(&app, &reg, &state, &edits).await)
}

/// 定时器与生命周期钩子调用的同步入口。
pub async fn sync_all(
    app: &tauri::AppHandle,
    reg: &Arc<PlaceRegistry>,
    state: &Shared,
    edits: &Arc<ExternalEdits>,
) -> SyncSummary {
    let Some(guard) = edits.try_begin() else {
        return SyncSummary::default();
    };
    edits.detect_changes();
    let sessions = edits.snapshot();
    let mut summary = SyncSummary { checked: sessions.len(), ..SyncSummary::default() };
    for mut session in sessions {
        if !session.editable || !session.dirty || session.conflict {
            if session.dirty {
                summary.pending += 1;
            }
            if session.conflict {
                summary.conflicts += 1;
            }
            continue;
        }
        match sync_one(reg, state, edits, &mut session).await {
            Ok((revision, uploaded, fingerprint)) => {
                let pending = session.pending_file.clone();
                let current_fingerprint = fingerprint_file(Path::new(&session.local_file)).ok();
                session.revision = revision.unwrap_or_default();
                session.remote_size = uploaded.len() as u64;
                session.synced_fingerprint = fingerprint.clone();
                session.dirty = current_fingerprint
                    .as_deref()
                    .is_some_and(|f| f != fingerprint);
                session.pending_file = None;
                session.pending_fingerprint = None;
                session.conflict = false;
                session.accepted_remote = None;
                session.uploading = false;
                session.last_error = None;
                session.updated_at = now_secs();
                if session.encrypted
                    && let Some(source) = session.source_file.as_deref()
                        && omy_core::fsatomic::write_atomic(Path::new(source), &uploaded).is_err() {
                            session.dirty = true;
                            session.last_error = Some(String::from("external_edit_source_failed"));
                            let _ = edits.update(session);
                            summary.failed += 1;
                            continue;
                        }
                if edits.update(session.clone()).is_err() {
                    summary.failed += 1;
                    continue;
                }
                if session.dirty {
                    let _ = std::fs::write(dirty_marker(Path::new(&session.local_file)), b"1");
                } else {
                    let _ = std::fs::remove_file(dirty_marker(Path::new(&session.local_file)));
                }
                if let Some(pending) = pending {
                    let _ = std::fs::remove_file(pending);
                }
                summary.synced += 1;
            }
            Err(SyncFailure::Unchanged(fingerprint)) => {
                let pending = session.pending_file.take();
                session.pending_fingerprint = None;
                session.synced_fingerprint = fingerprint;
                session.dirty = false;
                session.last_error = None;
                if edits.update(session.clone()).is_err() {
                    summary.failed += 1;
                    continue;
                }
                let _ = std::fs::remove_file(dirty_marker(Path::new(&session.local_file)));
                if let Some(pending) = pending {
                    let _ = std::fs::remove_file(pending);
                }
            }
            Err(SyncFailure::Conflict) => {
                session.conflict = true;
                session.uploading = false;
                session.last_error = Some(String::from("conflict"));
                if edits.update(session).is_err() {
                    summary.failed += 1;
                } else {
                    summary.conflicts += 1;
                }
            }
            Err(SyncFailure::Pending(code)) => {
                session.last_error = Some(code);
                if edits.update(session).is_err() {
                    summary.failed += 1;
                } else {
                    summary.pending += 1;
                }
            }
            Err(SyncFailure::Failed(code)) => {
                session.last_error = Some(code);
                let _ = edits.update(session);
                summary.failed += 1;
            }
        }
    }
    drop(guard);
    let _ = app.emit(SYNC_EVENT, &summary);
    summary
}

#[derive(Debug)]
enum SyncFailure {
    Unchanged(String),
    Conflict,
    Pending(String),
    Failed(String),
}

/// 备好要上传的字节，返回它们和对应的本地内容指纹。
///
/// `resume` 为真时优先接着用上次备好、可能已经传到一半的密文：重新加密会得到不同
/// 的字节，就没法靠内容认出「上次其实传成功了」。
async fn prepare_upload(
    state: &Shared,
    edits: &ExternalEdits,
    session: &mut Session,
    resume: bool,
) -> Result<(Vec<u8>, String), SyncFailure> {
    let local = tokio::fs::read(&session.local_file)
        .await
        .map_err(|_| SyncFailure::Failed(String::from("read_failed")))?;
    let fingerprint = fingerprint_bytes(&local);
    let discovered_pending = if session.encrypted && resume {
        session
            .pending_file
            .as_deref()
            .zip(session.pending_fingerprint.as_ref())
            .map(|(path, fingerprint)| (PathBuf::from(path), fingerprint.clone()))
            .filter(|(path, _)| path.is_file())
            .or_else(|| {
                session
                    .source_file
                    .as_deref()
                    .and_then(|source| find_pending(Path::new(source), &session.synced_fingerprint))
            })
    } else {
        None
    };
    if resume && fingerprint == session.synced_fingerprint && discovered_pending.is_none() {
        return Err(SyncFailure::Unchanged(fingerprint));
    }
    let mut transaction_fingerprint = fingerprint.clone();
    let upload = if session.encrypted {
        let source_path = session
            .source_file
            .as_deref()
            .ok_or_else(|| SyncFailure::Failed(String::from("external_edit_source_missing")))?;
        if let Some((pending, pending_fingerprint)) = discovered_pending {
            transaction_fingerprint = pending_fingerprint;
            session.pending_file = Some(pending.to_string_lossy().into_owned());
            session.pending_fingerprint = Some(transaction_fingerprint.clone());
            edits
                .update(session.clone())
                .map_err(|_| SyncFailure::Failed(String::from("external_edit_state_failed")))?;
            tokio::fs::read(&pending)
                .await
                .map_err(|_| SyncFailure::Failed(String::from("external_edit_source_missing")))?
        } else {
            let source = tokio::fs::read(source_path)
                .await
                .map_err(|_| SyncFailure::Failed(String::from("external_edit_source_missing")))?;
            let header = omy_core::file::peek_header(&source)
                .map_err(|_| SyncFailure::Failed(String::from("corrupted")))?;
            let keks: Vec<Kek> = state
                .with_session(|s| {
                    s.all_for(&header.vault_salt)
                        .into_iter()
                        .map(|c| c.kek)
                        .collect()
                })
                .unwrap_or_default();
            let private: Vec<omy_core::asymmetric::PrivateKey> = state.with_session(|s| s.private_keys().into_iter().map(|(_, k)| k).collect()).unwrap_or_default();
            if keks.is_empty() && private.is_empty() {
                return Err(SyncFailure::Pending(String::from("locked")));
            }
            let encrypted = tokio::task::spawn_blocking(move || {
                let prepared = omy_media::prepare(&local, &omy_media::PrepareOptions::default());
                let meta = omy_core::reencrypt::ReplacementMetadata {
                    thumbnail: prepared.thumbnail,
                    media_meta: prepared.media_meta,
                    moov_cache: prepared.moov_cache,
                };
                let mut nonce = [0u8; 7];
                omy_core::util::fill_random(&mut nonce);
                omy_core::reencrypt::replace_plaintext_preserving_slots_with_keys(
                    &source, &keks, &private, &local, &meta, nonce,
                )
                .map(|v| v.bytes)
                .map_err(|_| SyncFailure::Failed(String::from("encrypt_failed")))
            })
            .await
            .map_err(|_| SyncFailure::Failed(String::from("internal")))??;
            let pending = pending_path(Path::new(source_path), &fingerprint);
            omy_core::fsatomic::write_atomic(&pending, &encrypted)
                .map_err(|_| SyncFailure::Failed(String::from("external_edit_source_failed")))?;
            session.pending_file = Some(pending.to_string_lossy().into_owned());
            session.pending_fingerprint = Some(fingerprint.clone());
            edits
                .update(session.clone())
                .map_err(|_| SyncFailure::Failed(String::from("external_edit_state_failed")))?;
            encrypted
        }
    } else {
        local
    };
    Ok((upload, transaction_fingerprint))
}

async fn sync_one(
    reg: &PlaceRegistry,
    state: &Shared,
    edits: &ExternalEdits,
    session: &mut Session,
) -> Result<(Option<String>, Vec<u8>, String), SyncFailure> {
    let place = reg
        .get(&session.place_id)
        .ok_or_else(|| SyncFailure::Pending(String::from("remote_no_such_place")))?;
    let webdav = place
        .store
        .as_webdav()
        .ok_or_else(|| SyncFailure::Failed(String::from("external_edit_webdav_only")))?;
    let (upload, fingerprint) = prepare_upload(state, edits, session, true).await?;
    // 先记下「正在上传」再动手，被系统结束后重来时才知道半截文件是自己留下的。
    // 判断仍用动手之前的那份：这一次还什么都没传
    let before = session.clone();
    if !session.uploading {
        session.uploading = true;
        edits
            .update(session.clone())
            .map_err(|_| SyncFailure::Failed(String::from("external_edit_state_failed")))?;
    }
    let expected = (!before.revision.is_empty()).then_some(before.revision.as_str());
    match webdav
        .replace_if_unchanged(&before.remote_path, &upload, expected, |now| {
            before.may_replace(now, &upload)
        })
        .await
    {
        Ok(revision) => Ok((revision, upload, fingerprint)),
        Err(omy_remote::Error::Conflict) => Err(SyncFailure::Conflict),
        Err(e) if e.is_retryable() => Err(SyncFailure::Pending(String::from("remote_network"))),
        Err(_) => Err(SyncFailure::Failed(String::from("remote_failed"))),
    }
}

/// 等用户决定保留哪一份的文件。
#[derive(Debug, Clone, Serialize)]
pub struct ConflictItem {
    pub id: String,
    pub name: String,
    pub place: String,
}

/// 列出远端已被别处修改、本地也改过的文件。
#[tauri::command]
pub fn external_edit_conflicts(
    reg: tauri::State<'_, Arc<PlaceRegistry>>,
    state: tauri::State<'_, Shared>,
    edits: tauri::State<'_, Arc<ExternalEdits>>,
) -> Vec<ConflictItem> {
    let unlocked = state.is_unlocked();
    edits
        .snapshot()
        .into_iter()
        .filter(|s| s.conflict)
        .map(|s| ConflictItem {
            // 锁定时不能露出加密文件的真名，只给服务端上看得见的那个名字
            name: if s.encrypted && !unlocked {
                split_remote(&s.remote_path).1.to_owned()
            } else {
                s.display_name
            },
            place: reg.get(&s.place_id).map(|p| p.name.clone()).unwrap_or_default(),
            id: s.id,
        })
        .collect()
}

/// 冲突时保留哪一份。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Keep {
    /// 用本机改过的覆盖远端。
    Mine,
    /// 放弃本机的修改，以远端为准。
    Remote,
    /// 远端不动，本机改过的另存成旁边的一个新文件。
    Both,
}

/// 按用户的选择处理一个冲突，然后立即同步。
///
/// # Errors
///
/// 会话不存在、正在同步、另存时需要先解锁，或网络失败时返回；此时两份内容都还在。
#[tauri::command]
pub async fn external_edit_resolve(
    app: tauri::AppHandle,
    reg: tauri::State<'_, Arc<PlaceRegistry>>,
    state: tauri::State<'_, Shared>,
    edits: tauri::State<'_, Arc<ExternalEdits>>,
    id: String,
    keep: Keep,
) -> CmdResult<SyncSummary> {
    resolve(&reg, &state, &edits, &id, keep).await.inspect(|session| {
        // 已经删掉的副本，外部应用手里的授权也要收回，否则它还能把文件写回来
        if keep != Keep::Mine {
            revoke(&app, std::slice::from_ref(&session.local_file));
        }
    })?;
    Ok(sync_all(&app, &reg, &state, &edits).await)
}

async fn resolve(
    reg: &PlaceRegistry,
    state: &Shared,
    edits: &ExternalEdits,
    id: &str,
    keep: Keep,
) -> CmdResult<Session> {
    let _guard = edits.try_begin().ok_or_else(|| CmdError::code("external_edit_busy"))?;
    let mut session = edits
        .snapshot()
        .into_iter()
        .find(|s| s.id == id && s.conflict)
        .ok_or_else(|| CmdError::code("external_edit_no_conflict"))?;
    if keep == Keep::Remote {
        edits.discard(&session)?;
        return Ok(session);
    }
    let place = reg
        .get(&session.place_id)
        .ok_or_else(|| CmdError::code("remote_no_such_place"))?;
    let webdav = place
        .store
        .as_webdav()
        .ok_or_else(|| CmdError::code("external_edit_webdav_only"))?;
    if keep == Keep::Mine {
        let (remote, revision) = match webdav.read_with_revision(&session.remote_path).await {
            Ok((bytes, revision)) => (Some(bytes), revision),
            Err(omy_remote::Error::NotFound(_)) => (None, None),
            Err(e) => return Err(remote_error(&e)),
        };
        session.accepted_remote = Some(remote_fingerprint(remote.as_deref()));
        session.revision = revision.unwrap_or_default();
        session.conflict = false;
        session.last_error = None;
        edits.update(session.clone())?;
        return Ok(session);
    }
    let (bytes, _) =
        prepare_upload(state, edits, &mut session, false).await.map_err(|e| match e {
            SyncFailure::Pending(code) | SyncFailure::Failed(code) => CmdError::code(&code),
            SyncFailure::Unchanged(_) | SyncFailure::Conflict => CmdError::code("internal"),
        })?;
    // 名字从服务端上的那个改，不能用真名：加密文件的真名写到服务端就等于泄露
    let (dir, name) = split_remote(&session.remote_path);
    let caps = place
        .store
        .effective_capabilities(dir)
        .await
        .map_err(|e| remote_error(&e))?;
    omy_remote::commit_upload(
        place.store.as_ref(),
        caps,
        dir,
        &conflict_name(name, now_secs()),
        bytes.len() as u64,
        Box::new(std::io::Cursor::new(bytes)),
        None,
        omy_remote::OnExisting::Refuse,
    )
    .await
    .map_err(|e| remote_error(&e.inner))?;
    edits.discard(&session)?;
    Ok(session)
}

fn split_remote(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// `报告.docx` → `报告-conflict-1766600000.docx`，扩展名留在最后，仍能正常打开。
fn conflict_name(name: &str, stamp: u64) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem}-conflict-{stamp}.{ext}"),
        _ => format!("{name}-conflict-{stamp}"),
    }
}

fn stable_id(place: &str, path: &str) -> String {
    let mut data = Vec::with_capacity(place.len() + path.len() + 1);
    data.extend_from_slice(place.as_bytes());
    data.push(0);
    data.extend_from_slice(path.as_bytes());
    omy_core::util::blake2b_256(&data)
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn fingerprint_bytes(data: &[u8]) -> String {
    omy_core::util::blake2b_256(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn fingerprint_file(path: &Path) -> std::io::Result<String> {
    std::fs::read(path).map(|b| fingerprint_bytes(&b))
}

fn dirty_marker(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(".dirty");
    PathBuf::from(os)
}

fn pending_path(source: &Path, fingerprint: &str) -> PathBuf {
    source
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("pending-{fingerprint}.omy"))
}

fn find_pending(source: &Path, synced_fingerprint: &str) -> Option<(PathBuf, String)> {
    let parent = source.parent()?;
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(parent).ok()?.filter_map(Result::ok) {
        let path = entry.path();
        let Some(name) = entry.file_name().into_string().ok() else {
            continue;
        };
        let Some(fingerprint) = name
            .strip_prefix("pending-")
            .and_then(|name| name.strip_suffix(".omy"))
        else {
            continue;
        };
        if fingerprint.len() != 64
            || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
            || !path.is_file()
        {
            continue;
        }
        if fingerprint == synced_fingerprint {
            // 状态已经提交、只差删除文件时被杀：这是已完成事务的孤儿，不应重放。
            let _ = std::fs::remove_file(path);
            continue;
        }
        candidates.push((path, fingerprint.to_owned()));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    candidates.into_iter().next()
}

#[cfg(target_os = "android")]
fn load_state(path: &Path) -> std::io::Result<Stored> {
    if !path.is_file() {
        return Ok(Stored::default());
    }
    let bytes = std::fs::read(path)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn remote_error(e: &omy_remote::Error) -> CmdError {
    if let Some(e) = crate::feishu_cmds::permission_error(e) { return e; }
    let code = match e {
        omy_remote::Error::Unauthorized => "remote_unauthorized",
        omy_remote::Error::Forbidden => "remote_forbidden",
        omy_remote::Error::NotFound(_) => "remote_not_found",
        omy_remote::Error::Conflict => "external_edit_conflict",
        omy_remote::Error::RateLimited => "remote_rate_limited",
        omy_remote::Error::Unsupported(_) => "remote_unsupported",
        omy_remote::Error::Network(_) => "remote_network",
        _ => "remote_failed",
    };
    CmdError::with(code, serde_json::json!({ "detail": e.to_string() }))
}

#[cfg(target_os = "android")]
mod mobile {
    use serde::Serialize;
    use tauri::plugin::PluginHandle;

    const IDENTIFIER: &str = "org.omy.app";
    const CLASS: &str = "ExternalEditPlugin";

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct OpenArgs<'a> {
        path: &'a str,
        mime: &'a str,
        writable: bool,
        explicit_grant: bool,
    }

    #[derive(Serialize)]
    struct WatchArgs<'a> {
        path: &'a str,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct OpenLocalArgs<'a> {
        path: &'a str,
        mime: &'a str,
        extension: &'a str,
        appearance: &'a str,
        choose_application: bool,
    }

    #[derive(Serialize)]
    struct AssociationArgs<'a> {
        extension: &'a str,
    }

    #[derive(Serialize)]
    struct RevokeFilesArgs<'a> {
        paths: &'a [String],
    }
    #[derive(serde::Deserialize)]
    struct RootResult {
        path: String,
    }

    pub struct Plugin<R: tauri::Runtime>(PluginHandle<R>);

    impl<R: tauri::Runtime> Plugin<R> {
        fn root(&self) -> Result<std::path::PathBuf, String> {
            self.0
                .run_mobile_plugin::<RootResult>("editRoot", ())
                .map(|r| std::path::PathBuf::from(r.path))
                .map_err(|e| e.to_string())
        }

        fn watch(&self, path: &str) -> Result<(), String> {
            self.0
                .run_mobile_plugin::<serde_json::Value>("watchFile", WatchArgs { path })
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        fn open(
            &self,
            path: &str,
            mime: &str,
            writable: bool,
            explicit_grant: bool,
        ) -> Result<(), String> {
            self.0
                .run_mobile_plugin::<serde_json::Value>(
                    "openFile",
                    OpenArgs {
                        path,
                        mime,
                        writable,
                        explicit_grant,
                    },
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
        }

        pub(super) fn revoke_files(&self, paths: &[String]) -> Result<(), String> {
            self.0
                .run_mobile_plugin::<serde_json::Value>(
                    "revokeFiles",
                    RevokeFilesArgs { paths },
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
        }

        fn open_local(
            &self,
            path: &str,
            mime: &str,
            extension: &str,
            choose_application: bool,
            appearance: &str,
        ) -> Result<crate::plain::OpenExternalResult, String> {
            self.0
                .run_mobile_plugin::<crate::plain::OpenExternalResult>(
                    "openLocalFile",
                    OpenLocalArgs {
                        path,
                        mime,
                        extension,
                        appearance,
                        choose_application,
                    },
                )
                .map_err(|e| e.to_string())
        }

        fn list_associations(&self) -> Result<crate::plain::FileAssociations, String> {
            self.0
                .run_mobile_plugin::<crate::plain::FileAssociations>("listFileAssociations", ())
                .map_err(|e| e.to_string())
        }

        fn clear_association(&self, extension: &str) -> Result<(), String> {
            self.0
                .run_mobile_plugin::<serde_json::Value>(
                    "clearFileAssociation",
                    AssociationArgs { extension },
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
    }

    pub fn init<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
        tauri::plugin::Builder::new("omy-external-edit")
            .setup(|app, api| {
                let handle = api.register_android_plugin(IDENTIFIER, CLASS)?;
                tauri::Manager::manage(app, Plugin(handle));
                Ok(())
            })
            .build()
    }

    pub fn root(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
        use tauri::Manager as _;
        app.try_state::<Plugin<tauri::Wry>>()
            .ok_or_else(|| String::from("外部编辑插件未注册"))?
            .root()
    }

    pub fn watch(app: &tauri::AppHandle, path: &std::path::Path) -> Result<(), String> {
        use tauri::Manager as _;
        app.try_state::<Plugin<tauri::Wry>>()
            .ok_or_else(|| String::from("外部编辑插件未注册"))?
            .watch(&path.to_string_lossy())
    }
    pub fn open(
        app: &tauri::AppHandle,
        path: &std::path::Path,
        mime: &str,
        writable: bool,
        explicit_grant: bool,
    ) -> Result<(), String> {
        use tauri::Manager as _;
        app.try_state::<Plugin<tauri::Wry>>()
            .ok_or_else(|| String::from("外部编辑插件未注册"))?
            .open(&path.to_string_lossy(), mime, writable, explicit_grant)
    }

    pub fn open_local(
        app: &tauri::AppHandle,
        path: &std::path::Path,
        mime: &str,
        extension: &str,
        choose_application: bool,
        appearance: &str,
    ) -> Result<crate::plain::OpenExternalResult, String> {
        use tauri::Manager as _;
        app.try_state::<Plugin<tauri::Wry>>()
            .ok_or_else(|| String::from("外部编辑插件未注册"))?
            .open_local(
                &path.to_string_lossy(),
                mime,
                extension,
                choose_application,
                appearance,
            )
    }

    pub fn list_associations(
        app: &tauri::AppHandle,
    ) -> Result<crate::plain::FileAssociations, String> {
        use tauri::Manager as _;
        app.try_state::<Plugin<tauri::Wry>>()
            .ok_or_else(|| String::from("外部编辑插件未注册"))?
            .list_associations()
    }

    pub fn clear_association(app: &tauri::AppHandle, extension: &str) -> Result<(), String> {
        use tauri::Manager as _;
        app.try_state::<Plugin<tauri::Wry>>()
            .ok_or_else(|| String::from("外部编辑插件未注册"))?
            .clear_association(extension)
    }
}

#[cfg(target_os = "android")]
pub fn native_root(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    mobile::root(app)
}

#[cfg(target_os = "android")]
pub fn open_local(
    app: &tauri::AppHandle,
    path: &Path,
    mime: &str,
    extension: &str,
    choose_application: bool,
    appearance: &str,
) -> Result<crate::plain::OpenExternalResult, String> {
    mobile::open_local(app, path, mime, extension, choose_application, appearance)
}

#[cfg(target_os = "android")]
pub fn list_file_associations(
    app: &tauri::AppHandle,
) -> Result<crate::plain::FileAssociations, String> {
    mobile::list_associations(app)
}

#[cfg(target_os = "android")]
pub fn clear_file_association(app: &tauri::AppHandle, extension: &str) -> Result<(), String> {
    mobile::clear_association(app, extension)
}

#[cfg(target_os = "android")]
pub fn restore_watchers(app: &tauri::AppHandle, edits: &ExternalEdits) {
    for session in edits.snapshot().into_iter().filter(|s| s.editable) {
        let path = PathBuf::from(session.local_file);
        if path.is_file() {
            let _ = mobile::watch(app, &path);
        }
    }
}

/// 锁定时撤销加密工作副本的 URI 授权；普通文件的包级授权不受影响。
pub fn revoke_encrypted_grants(app: &tauri::AppHandle, edits: &ExternalEdits) {
    let paths: Vec<String> = edits
        .snapshot()
        .into_iter()
        .filter(|session| session.encrypted)
        .map(|session| session.local_file)
        .collect();
    revoke(app, &paths);
}

/// 收回外部应用对这些工作副本的访问权。只有 Android 会给出这种授权。
fn revoke(app: &tauri::AppHandle, paths: &[String]) {
    #[cfg(target_os = "android")]
    {
        use tauri::Manager as _;

        if paths.is_empty() {
            return;
        }
        if let Some(plugin) = app.try_state::<mobile::Plugin<tauri::Wry>>()
            && let Err(error) = plugin.revoke_files(paths)
        {
            eprintln!("[omy] 撤销外部编辑授权失败: {error}");
        }
    }
    #[cfg(not(target_os = "android"))]
    let _ = (app, paths);
}

#[cfg(target_os = "android")]
pub use mobile::init;

fn open_native(
    app: &tauri::AppHandle,
    path: &Path,
    mime: &str,
    writable: bool,
    explicit_grant: bool,
) -> CmdResult<()> {
    #[cfg(target_os = "android")]
    {
        mobile::open(app, path, mime, writable, explicit_grant)
            .map_err(|e| CmdError::with("open_failed", serde_json::json!({ "detail": e })))
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (app, path, mime, writable, explicit_grant);
        Err(CmdError::code("external_edit_android_only"))
    }
}

/// 只有原本就是明文的普通文件可以在外部应用中保留包级授权。
const fn explicit_grant_allowed(encrypted: bool) -> bool {
    !encrypted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_id_is_stable_and_does_not_leak_path() {
        let a = stable_id("p1", "/私人/报告.docx");
        assert_eq!(a, stable_id("p1", "/私人/报告.docx"));
        assert_ne!(a, stable_id("p2", "/私人/报告.docx"));
        assert!(!a.contains("报告"), "URI 路径不能泄露远端目录");
    }

    #[test]
    fn explicit_grant_is_never_used_for_decrypted_working_copies() {
        assert!(
            explicit_grant_allowed(false),
            "普通文件退出 Omy 后仍应允许已选应用重新打开"
        );
        assert!(
            !explicit_grant_allowed(true),
            "加密文件的明文工作副本绝不能获得长期包级授权"
        );
    }

    fn session(dir: &Path, id: &str, encrypted: bool, dirty: bool) -> Session {
        let sdir = dir.join("files").join(id);
        let _ = std::fs::create_dir_all(&sdir);
        let local = sdir.join("doc.txt");
        let _ = std::fs::write(&local, b"plaintext");
        let source = sdir.join("source.omy");
        let _ = std::fs::write(&source, b"cipher");
        Session {
            version: STATE_VERSION,
            id: id.to_owned(),
            place_id: String::from("p"),
            remote_path: String::from("/doc.txt"),
            display_name: String::from("doc.txt"),
            mime: String::from("text/plain"),
            encrypted,
            editable: true,
            remote_size: 6,
            revision: String::from("r1"),
            local_file: local.to_string_lossy().into_owned(),
            source_file: encrypted.then(|| source.to_string_lossy().into_owned()),
            pending_file: None,
            pending_fingerprint: None,
            synced_fingerprint: fingerprint_file(&local).unwrap_or_default(),
            dirty,
            conflict: false,
            accepted_remote: None,
            uploading: false,
            last_error: None,
            updated_at: 0,
        }
    }

    #[test]
    fn only_content_we_know_may_be_replaced() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("omy-ext-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut enc = session(&root, "enc", true, true);
        // 不这样会怎样：拿明文的指纹去比密文，永远对不上，每次同步都报冲突
        assert!(enc.may_replace(Some(b"cipher"), b"new version"));
        assert!(!enc.may_replace(Some(b"someone else's"), b"new version"));
        assert!(!enc.may_replace(None, b"new version"), "远端被删掉也要问用户，不能悄悄重建");
        assert!(session(&root, "plain", false, true).may_replace(Some(b"plaintext"), b"new version"));

        // 用户同意盖掉的只是他当时知道的那一份
        enc.accepted_remote = Some(remote_fingerprint(Some(b"someone else's")));
        assert!(enc.may_replace(Some(b"someone else's"), b"new version"));
        assert!(!enc.may_replace(Some(b"changed yet again"), b"new version"));

        // 传到一半断掉留下的前半截是自己的；没传过就不能这么认
        assert!(!enc.may_replace(Some(b"new ver"), b"new version"));
        enc.uploading = true;
        assert!(enc.may_replace(Some(b"new ver"), b"new version"));
        assert!(!enc.may_replace(Some(b"not ours"), b"new version"));
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn keeping_the_remote_copy_leaves_no_plaintext_behind() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("omy-ext-discard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let edits = ExternalEdits::with_root(&root);
        let mut s = session(&root, "c", true, true);
        s.conflict = true;
        let pending = pending_path(Path::new(s.source_file.as_deref().ok_or("source")?), "f");
        std::fs::write(&pending, b"pending")?;
        std::fs::write(dirty_marker(Path::new(&s.local_file)), b"1")?;
        s.pending_file = Some(pending.to_string_lossy().into_owned());
        edits.upsert(s.clone()).map_err(|_| "upsert")?;
        edits.discard(&s).map_err(|_| "discard")?;
        assert!(edits.snapshot().is_empty());
        assert!(!root.join("files").join("c").exists(), "明文副本与待传的密文都要删干净");
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn sync_can_run_again_after_being_interrupted() {
        let edits = ExternalEdits::new();
        {
            let _busy = edits.try_begin();
            assert!(edits.try_begin().is_none(), "同一时刻只能有一次同步");
        }
        // 不这样会怎样：中途返回后占用没放开，之后每次同步都直接跳过
        assert!(edits.try_begin().is_some());
    }

    #[test]
    fn conflict_copy_keeps_the_extension() {
        assert_eq!(conflict_name("报告.docx", 7), "报告-conflict-7.docx");
        assert_eq!(conflict_name("README", 7), "README-conflict-7");
        assert_eq!(conflict_name(".profile", 7), ".profile-conflict-7");
        assert_eq!(split_remote("/a/b.txt"), ("/a", "b.txt"));
    }

    /// 锁定时删掉加密文件的明文副本，但保留有未同步改动的与普通文件的。
    ///
    /// 不这样会怎样：锁定只撤销授权，明文副本一直躺在私有目录里，下次
    /// 只读打开还会直接复用；反过来若连 dirty 的也删，用户在外部应用里的
    /// 修改就丢了。
    #[test]
    fn purge_removes_clean_encrypted_plaintext_only() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("omy-ext-purge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let edits = ExternalEdits::with_root(&root);
        let clean = session(&root, "clean", true, false);
        let dirty = session(&root, "dirty", true, true);
        let plain = session(&root, "plain", false, false);
        for s in [clean.clone(), dirty.clone(), plain.clone()] {
            edits.upsert(s).map_err(|_| "upsert")?;
        }
        assert_eq!(edits.purge_encrypted_plaintext(), 1);
        assert!(!Path::new(&clean.local_file).exists(), "加密且已同步的明文必须删掉");
        assert!(!Path::new(clean.source_file.as_deref().ok_or("src")?).exists());
        assert!(Path::new(&dirty.local_file).exists(), "有未同步改动的不能删");
        assert!(Path::new(&plain.local_file).exists(), "普通文件本就是明文，不动");
        let ids: Vec<String> = edits.snapshot().into_iter().map(|s| s.id).collect();
        assert!(!ids.contains(&String::from("clean")));
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn dirty_marker_is_next_to_file() {
        assert_eq!(
            dirty_marker(Path::new("C:/cache/a.docx")),
            PathBuf::from("C:/cache/a.docx.dirty")
        );
    }

    #[test]
    fn old_state_without_pending_transaction_still_loads() {
        let json = r#"{
            "version":1,"id":"s","place_id":"p","remote_path":"/a.omy",
            "display_name":"a.txt","mime":"text/plain","encrypted":true,
            "editable":true,"remote_size":12,"revision":"etag:x",
            "local_file":"C:/work/a.txt","source_file":"C:/work/source.omy",
            "synced_fingerprint":"abc","dirty":true,"conflict":false,
            "last_error":null,"updated_at":1
        }"#;
        let session: Session = serde_json::from_str(json).expect("旧状态应继续兼容");
        assert!(
            session.pending_file.is_none(),
            "旧状态不能凭空生成待上传文件"
        );
        assert!(
            session.pending_fingerprint.is_none(),
            "旧状态不能凭空生成事务指纹"
        );
    }

    #[test]
    fn pending_transaction_is_kept_inside_session_directory() {
        assert_eq!(
            pending_path(
                Path::new("C:/external-edit/files/id/source.omy"),
                &"ab".repeat(32),
            ),
            PathBuf::from(format!(
                "C:/external-edit/files/id/pending-{}.omy",
                "ab".repeat(32)
            ))
        );
    }

    #[test]
    fn pending_discovery_drops_committed_orphan_and_keeps_new_transaction() {
        let dir = std::env::temp_dir().join(format!(
            "omy-external-edit-pending-{}-{}",
            std::process::id(),
            now_secs()
        ));
        std::fs::create_dir_all(&dir).expect("创建测试目录");
        let source = dir.join("source.omy");
        std::fs::write(&source, b"source").expect("写源文件");
        let old = "11".repeat(32);
        let new = "22".repeat(32);
        let old_pending = pending_path(&source, &old);
        let new_pending = pending_path(&source, &new);
        std::fs::write(&old_pending, b"old").expect("写已提交孤儿事务");
        std::fs::write(&new_pending, b"new").expect("写真正待处理事务");

        let found = find_pending(&source, &old).expect("应发现未完成事务");
        assert_eq!(found, (new_pending.clone(), new));
        assert!(!old_pending.exists(), "已提交事务的孤儿文件必须清理");
        assert!(new_pending.exists(), "未完成事务必须保留供重启恢复");
        let _ = std::fs::remove_dir_all(dir);
    }
}
