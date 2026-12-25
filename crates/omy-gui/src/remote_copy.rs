//! 远程位置之间的复制上传。
//!
//! 源始终按固定窗口读取，目标始终消费异步流。两者之间只有一个固定容量的
//! duplex 管道，因此下载快于上传时会自然背压，不会把整个文件堆进内存。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use omy_remote::source::Progress as _;
use omy_remote::{Error as RemoteError, RemoteStore, UploadMediaHint};
use tokio::io::AsyncWriteExt as _;

use crate::commands::{CmdError, CmdResult, Shared};
use crate::place_cmds::{build_remote_source_with_cache, RemoteFileRef};
use crate::place_files::RemoteCache;
use crate::places::PlaceRegistry;
use crate::transfers::{TaskHandle, TaskKind, TaskProgress, TaskState, Transfers};

/// 每次从源端读取 8 MiB。一次请求可合并多个缓存块，减少高速链路上的调度与请求开销。
const COPY_CHUNK: u64 = 8 * 1024 * 1024;
/// 下载与上传之间最多积压 64 MiB，吸收短时速率抖动；达到上限后仍会背压下载。
const PIPE_CAPACITY: usize = 64 * 1024 * 1024;

/// 远程来源采用哪种中转方式。
#[derive(Debug, Clone, Copy, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CopyMode {
    /// 通过既有版本化块缓存读取，并在首块前标记为永久。
    PermanentCache,
    /// 只经过固定容量内存管道，不写本地缓存。
    Memory,
}

/// 发起一次远程到远程复制所需的完整描述。
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct RemoteCopyRequest {
    pub source: RemoteFileRef,
    pub target_place_id: String,
    pub target_dir: String,
    pub target_name: String,
    pub mode: CopyMode,
    /// 首次发起任务时从源端真实元数据解析，重试沿用，避免永久缓存已齐全时仍因
    /// 源消息暂时不可达而无法上传；前端请求不接受也不持久化此字段。
    #[serde(skip)]
    pub(crate) media_hint: Option<UploadMediaHint>,
}

/// 复制任务重试登记。只驻留内存，不把文件名和远程路径写入额外日志或配置。
#[derive(Debug, Default)]
pub struct CopyRetryStore {
    reqs: Mutex<HashMap<u64, RemoteCopyRequest>>,
}

impl CopyRetryStore {
    pub fn remember(&self, id: u64, req: RemoteCopyRequest) {
        if let Ok(mut reqs) = self.reqs.lock() {
            reqs.insert(id, req);
        }
    }

    #[must_use]
    pub fn get(&self, id: u64) -> Option<RemoteCopyRequest> {
        self.reqs.lock().ok().and_then(|reqs| reqs.get(&id).cloned())
    }

    pub fn forget(&self, id: u64) {
        if let Ok(mut reqs) = self.reqs.lock() {
            reqs.remove(&id);
        }
    }
}

/// 启动一条远程到远程复制任务。
#[tauri::command]
pub async fn remote_copy(
    app: tauri::AppHandle,
    reg: tauri::State<'_, Arc<PlaceRegistry>>,
    state: tauri::State<'_, Shared>,
    cache: tauri::State<'_, Arc<RemoteCache>>,
    xfer: tauri::State<'_, Arc<Transfers>>,
    retries: tauri::State<'_, Arc<CopyRetryStore>>,
    mut req: RemoteCopyRequest,
) -> CmdResult<u64> {
    let keks = crate::place_keys::unlock_keks(&state);
    crate::telegram_cmds::ensure_connected(&reg, &req.source.place_id, &keks).await?;
    if req.target_place_id != req.source.place_id {
        crate::telegram_cmds::ensure_connected(&reg, &req.target_place_id, &keks).await?;
    }
    if let Some(source) = reg.get(&req.source.place_id)
        && let Some(metadata) = source.store.stat(&req.source.path).await.map_err(remote_cmd_error)? {
        req.source.size = metadata.size.ok_or_else(|| CmdError::code("remote_copy_invalid"))?;
    }
    validate_request(&reg, &req).await?;
    let target = reg
        .get(&req.target_place_id)
        .ok_or_else(|| CmdError::code("remote_no_such_place"))?;
    if target.store.kind() == "telegram" {
        let source = reg
            .get(&req.source.place_id)
            .ok_or_else(|| CmdError::code("remote_no_such_place"))?;
        req.media_hint = source
            .store
            .upload_media_hint(&req.source.path)
            .await
            .map_err(remote_cmd_error)?;
    }

    let source_name = req
        .source
        .name
        .clone()
        .unwrap_or_else(|| req.source.path.clone());
    let target = reg
        .get(&req.target_place_id)
        .map_or_else(|| req.target_place_id.clone(), |place| place.name.clone());
    let handle = xfer.start(&app, TaskKind::Upload, source_name, target, req.source.size);
    let id = handle.id();
    retries.remember(id, req.clone());
    spawn_copy(
        app,
        Arc::clone(&reg),
        Arc::clone(&cache),
        Arc::clone(&xfer),
        req,
        handle,
    );
    Ok(id)
}

/// 重跑一条失败的复制任务。Telegram 作为目标时会从头上传；永久缓存模式下，
/// 源端已经缓存的分块仍会直接命中，因此不重复下载。
pub fn retry_copy(
    app: tauri::AppHandle,
    reg: Arc<PlaceRegistry>,
    cache: Arc<RemoteCache>,
    xfer: Arc<Transfers>,
    retries: &CopyRetryStore,
    id: u64,
) -> CmdResult<u64> {
    let req = retries
        .get(id)
        .ok_or_else(|| CmdError::code("remote_retry_expired"))?;
    let handle = xfer
        .reset_running(&app, id)
        .ok_or_else(|| CmdError::code("remote_retry_not_failed"))?;
    spawn_copy(app, reg, cache, xfer, req, handle);
    Ok(id)
}

pub(crate) async fn validate_request(reg: &PlaceRegistry, req: &RemoteCopyRequest) -> CmdResult<()> {
    if req.target_name.trim().is_empty() {
        return Err(CmdError::code("remote_copy_invalid"));
    }
    let target = reg
        .get(&req.target_place_id)
        .ok_or_else(|| CmdError::code("remote_no_such_place"))?;
    let caps = target
        .store
        .effective_capabilities(&req.target_dir)
        .await
        .map_err(remote_cmd_error)?;
    if !caps.write {
        return Err(CmdError::code("remote_readonly"));
    }
    if req.source.place_id == req.target_place_id
        && let Some(target_id) = target.store.child_id(&req.target_dir, &req.target_name)
        && target_id == req.source.path
    {
        return Err(CmdError::code("remote_copy_same_target"));
    }
    // 路径型目标不能静默覆盖同名对象。Telegram 允许同名消息，且列表分页无法
    // 证明“整个对话里不存在同名”，所以只对可预知 child_id 的存储做这项检查。
    if target.store.child_id(&req.target_dir, &req.target_name).is_some() {
        omy_remote::ensure_vacant(
            target.store.as_ref(),
            &req.target_dir,
            &req.target_name,
            omy_remote::OnExisting::Refuse,
        )
        .await
        .map_err(remote_cmd_error)?;
    }
    Ok(())
}

fn spawn_copy(
    app: tauri::AppHandle,
    reg: Arc<PlaceRegistry>,
    cache: Arc<RemoteCache>,
    xfer: Arc<Transfers>,
    req: RemoteCopyRequest,
    handle: Arc<TaskHandle>,
) {
    tauri::async_runtime::spawn(async move {
        let cooldown = || {
            [&req.source.place_id, &req.target_place_id]
                .into_iter()
                .filter_map(|id| reg.get(id)?.store.cooldown())
                .max()
        };
        let result = xfer
            .through_limits(&app, &handle, cooldown, || async {
                execute_copy(&app, &reg, &cache, &xfer, &req, &handle)
                    .await
                    .map_err(|code| CmdError::code(&code))
            })
            .await;
        if handle.is_canceled() {
            return;
        }
        match result {
            Ok(()) => xfer.finish(&app, handle.id(), TaskState::Done),
            Err(e) => xfer.finish(&app, handle.id(), TaskState::failed(e.code)),
        }
    });
}

pub(crate) async fn execute_copy(
    app: &tauri::AppHandle,
    reg: &PlaceRegistry,
    cache: &RemoteCache,
    xfer: &Arc<Transfers>,
    req: &RemoteCopyRequest,
    handle: &Arc<TaskHandle>,
) -> Result<(), String> {
    let target = reg
        .get(&req.target_place_id)
        .ok_or_else(|| String::from("remote_no_such_place"))?;
    let caps = target
        .store
        .effective_capabilities(&req.target_dir)
        .await
        .map_err(|e| task_error(app, &e, &req.target_place_id))?;
    if !caps.write {
        return Err(String::from("remote_readonly"));
    }

    let media_hint = req.media_hint.clone();

    let cache_snapshot = match req.mode {
        CopyMode::PermanentCache => cache.snapshot(),
        CopyMode::Memory => None,
    };
    let source = build_remote_source_with_cache(reg, cache_snapshot, &req.source)
        .await
        .map_err(|e| { crate::feishu_cmds::emit_permission(app, &e, &req.source.place_id); e.code })?;
    if req.mode == CopyMode::PermanentCache {
        // 首次永久缓存也会读网络，必须离开 async worker，且与后续上传一样响应暂停/取消。
        let mut progress = TaskProgress::new(app, xfer, handle);
        tokio::task::block_in_place(|| source.pin_with_progress(&mut progress)).map_err(|e| task_error(app, &e, &req.source.place_id))?;
    }

    let (mut writer, reader) = tokio::io::duplex(PIPE_CAPACITY);
    let total = source.total_size();
    if total != req.source.size { return Err(String::from("remote_conflict")); }
    let mut progress = TaskProgress::new(app, xfer, handle);

    // RemoteSource 在内部用 runtime Handle 驱动异步 provider，因此整段读取必须
    // 离开 async worker。写端进入有界 duplex；队列满时 write_all 阻塞，背压下载。
    let producer = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let runtime = tokio::runtime::Handle::current();
        let mut offset = 0u64;
        while offset < total {
            // 先报进度再读：暂停、取消都在这里停住，不会多发一次请求
            if !progress.advance(offset) {
                return Err(String::from("remote_canceled"));
            }
            let want = (total - offset).min(COPY_CHUNK);
            let bytes = source
                .read_raw_range_with(offset, want, &mut progress)
                .map_err(|_| String::from("remote_network"))?;
            if bytes.is_empty() {
                return Err(String::from("remote_copy_short_read"));
            }
            runtime
                .block_on(writer.write_all(&bytes))
                .map_err(|_| String::from("remote_copy_target_closed"))?;
            offset = offset.saturating_add(bytes.len() as u64);
        }
        if !progress.advance(total) {
            return Err(String::from("remote_canceled"));
        }
        runtime
            .block_on(writer.shutdown())
            .map_err(|_| String::from("remote_copy_target_closed"))
    });

    // 临时名/直接写策略、改名与失败清理全部收进 omy_remote::commit_upload，
    // 不再在 GUI 与 CLI 各写一份。这里只负责把字节喂进管道。
    let commit = omy_remote::commit_upload(
        target.store.as_ref(),
        caps,
        &req.target_dir,
        &req.target_name,
        total,
        Box::new(reader),
        media_hint.as_ref(),
        omy_remote::OnExisting::Refuse,
    )
    .await;
    let producer_result = producer
        .await
        .map_err(|_| String::from("remote_copy_worker_failed"))?;

    let entry = match commit {
        Ok(entry) => entry,
        Err(ce) => {
            if let Some(error) = crate::feishu_cmds::permission_error(&ce.inner) { crate::feishu_cmds::emit_permission(app, &error, &req.target_place_id); }
            // 写入/改名失败的临时对象已在 commit_upload 内尽力清理。
            return Err(if ce.residue {
                String::from("remote_copy_residue")
            } else {
                remote_code(&ce.inner).to_owned()
            });
        }
    };
    // 生产者在 write_stream 正常返回后才可能失败的竞态：上传其实已完整落盘并改名，
    // 但读侧收尾报错。此时按失败清理掉刚提交的对象，避免「任务失败却有个文件在那」。
    if let Err(code) = producer_result {
        let cleaned =
            omy_remote::cleanup_remote(target.store.as_ref(), caps, Some(&entry.id)).await;
        return Err(if cleaned { code } else { String::from("remote_copy_residue") });
    }
    xfer.tick(app, handle);
    Ok(())
}

fn task_error(app: &tauri::AppHandle, e: &RemoteError, place_id: &str) -> String {
    if let Some(error) = crate::feishu_cmds::permission_error(e) { crate::feishu_cmds::emit_permission(app, &error, place_id); }
    remote_code(e).to_owned()
}
fn remote_cmd_error(e: RemoteError) -> CmdError {
    crate::feishu_cmds::permission_error(&e).unwrap_or_else(|| CmdError::code(remote_code(&e)))
}

pub(crate) fn remote_code(e: &RemoteError) -> &'static str {
    match e {
        RemoteError::FeishuPermission(_) => "feishu_permission_required",
        RemoteError::FeishuOAuth(_) => "feishu_oauth_failed",
        RemoteError::FeishuPreflight(_) => "feishu_app_check_required",
        RemoteError::Unauthorized => "remote_unauthorized",
        RemoteError::Forbidden => "remote_forbidden",
        RemoteError::NotFound(_) => "remote_not_found",
        RemoteError::RateLimited => "remote_rate_limited",
        RemoteError::Unsupported(_) => "remote_unsupported",
        RemoteError::Network(_) => "remote_network",
        RemoteError::AlreadyExists(_) => "target_exists",
        RemoteError::TooLarge(_) => "remote_too_large",
        RemoteError::Conflict => "remote_conflict",
        RemoteError::Uncertain(_) => "feishu_uncertain",
        RemoteError::Protocol(_) | RemoteError::Io(_) => "remote_failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_queue_is_bounded() {
        assert_eq!(COPY_CHUNK, 8 * 1024 * 1024);
        assert_eq!(PIPE_CAPACITY, 64 * 1024 * 1024);
        assert!(PIPE_CAPACITY >= COPY_CHUNK as usize);
        assert_eq!(
            PIPE_CAPACITY % COPY_CHUNK as usize,
            0,
            "完整窗口能留在管道中，避免固定产生半窗口尾巴"
        );
    }
}
