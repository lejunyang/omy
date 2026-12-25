//! 飞书普通 file/folder 驱动：列表不预下载每个文件，大小由有界 Range 探测。
//! 公共接口不保证文件内容版本号；每次重新列目录刷新缓存世代，绝不把 mtime 当强版本。
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;
use reqwest::{Method, Response, StatusCode};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Mutex;
use super::auth::{OAuthClient, api_data, network, protocol};
use super::session::{Identity, Session};
use super::permissions::{self, PermissionIssue, PermissionKind, PermissionReport};
use crate::{Capabilities, Entry, Error, RemoteStore, Result};

const BLOCK_SIZE: u64 = 4 * 1024 * 1024;
const MAX_RANGE: u64 = 32 * 1024 * 1024;
type Gate = Arc<Mutex<tokio::time::Instant>>;
static GATES: OnceLock<StdMutex<HashMap<String, Gate>>> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct FeishuConfig { pub identity: Identity, pub writable: bool }
struct Known { entry: Entry, etag: Option<String> }

pub struct FeishuStore {
    cfg: FeishuConfig,
    session: Option<Arc<Session>>,
    oauth: OAuthClient,
    gate: Gate,
    known: StdMutex<HashMap<String, Known>>,
    generation: StdMutex<String>,
}
impl std::fmt::Debug for FeishuStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_struct("FeishuStore").field("writable", &self.cfg.writable).finish_non_exhaustive() }
}
impl FeishuStore {
    pub fn new(cfg: FeishuConfig, session: Option<Arc<Session>>) -> Result<Self> { Self::with_client(cfg, session, OAuthClient::new()?) }
    pub(crate) fn with_client(cfg: FeishuConfig, session: Option<Arc<Session>>, oauth: OAuthClient) -> Result<Self> {
        let key = format!("{}\0{}", cfg.identity.app_id, cfg.identity.account_id);
        let gate = GATES.get_or_init(|| StdMutex::new(HashMap::new())).lock().map_err(|_| protocol())?
            .entry(key).or_insert_with(|| Arc::new(Mutex::new(tokio::time::Instant::now()))).clone();
        Ok(Self { cfg, session, oauth, gate, known: StdMutex::new(HashMap::new()), generation: StdMutex::new(crate::virtuals::random_id()) })
    }
    pub fn config(&self) -> &FeishuConfig { &self.cfg }
    pub fn session(&self) -> Option<&Arc<Session>> { self.session.as_ref() }
    pub fn cache_generation(&self) -> String { self.generation.lock().map(|s| s.clone()).unwrap_or_default() }
    async fn request(&self, method: Method, path: &str) -> Result<reqwest::RequestBuilder> {
        let tokens = self.session.as_ref().ok_or(Error::Unauthorized)?.tokens().await?;
        Ok(self.oauth.http.request(method, format!("{}{}", self.oauth.api, path)).bearer_auth(&tokens.access_token))
    }
    async fn rate_guard(&self) -> tokio::sync::MutexGuard<'_, tokio::time::Instant> {
        let mut gate = self.gate.lock().await;
        tokio::time::sleep_until(*gate).await;
        *gate = tokio::time::Instant::now() + Duration::from_millis(210);
        gate
    }
    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<serde_json::Value> {
        let _gate = self.rate_guard().await;
        api_data(self.request(Method::GET, path).await?.query(query).send().await.map_err(network)?, &self.cfg.identity.app_id).await
    }
    async fn mutation(&self, path: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
        let _gate = self.rate_guard().await;
        let response = self.request(Method::POST, path).await?.json(body).send().await.map_err(|_| Error::Uncertain("feishu_write"))?;
        mutation_data(response, &self.cfg.identity.app_id).await
    }
    fn known_entry(&self, token: &str) -> Option<Entry> { self.known.lock().ok()?.get(token).map(|k| k.entry.clone()) }
    fn remember(&self, token: String, entry: Entry, etag: Option<String>) -> Result<()> {
        self.known.lock().map_err(|_| protocol())?.insert(token, Known { entry, etag }); Ok(())
    }
    fn new_generation(&self) -> Result<()> { *self.generation.lock().map_err(|_| protocol())? = crate::virtuals::random_id(); Ok(()) }

    /// 只读检查，不通过创建文件来猜测目录写权限，也不遍历/下载整个目录。
    pub async fn permission_report(&self) -> Result<PermissionReport> {
        let tokens = self.session.as_ref().ok_or(Error::Unauthorized)?.tokens().await?;
        let mut report = permissions::report(&tokens, &self.cfg.identity.app_id, &self.cfg.identity.root_folder, self.cfg.writable);
        if !permissions::has_any(&tokens, permissions::LIST) {
            report.issue = Some(PermissionIssue::new(PermissionKind::AuthorizationScope, &self.cfg.identity.app_id, permissions::LIST));
            return Ok(report);
        }
        // 只请求一页且不污染浏览世代/缓存；列表成功仅证明此目录可列出。
        match self.get("/open-apis/drive/v1/files", &[("folder_token", &self.cfg.identity.root_folder), ("page_size", "1")]).await {
            Ok(data) if data.get("files").is_some_and(|v| v.is_array()) => report.directory_access = "readable",
            Ok(_) => return Err(protocol()),
            Err(Error::FeishuPermission(issue)) => { report.directory_access = "denied"; report.issue = Some(*issue); }
            Err(e) => return Err(e),
        }
        if report.issue.is_none() {
            report.issue = permissions::require_login(&tokens, &self.cfg.identity.app_id, self.cfg.writable).err()
                .and_then(|e| if let Error::FeishuPermission(issue) = e { Some(*issue) } else { None });
        }
        Ok(report)
    }
    /// 兼容 CLI 的 /名称路径；同名多个对象必须拒绝，不按第一个猜测。
    pub async fn resolve(&self, raw: &str) -> Result<Entry> {
        let raw = raw.trim_start_matches('/');
        if raw.is_empty() { return Ok(entry(folder_id(&self.cfg.identity.root_folder), String::new(), true)); }
        let (anchor, path) = raw.split_once('/').filter(|(a,_)| a.starts_with("fs:folder:")).unwrap_or(("",raw));
        if let Some((is_dir, token)) = parse_id(if anchor.is_empty() { raw } else { anchor })? {
            if !anchor.is_empty() && !is_dir { return Err(protocol()); }
            if anchor.is_empty() {
                if let Some(entry) = self.known_entry(token) {
                    if entry.is_dir != is_dir { return Err(Error::Conflict); }
                    return Ok(entry);
                }
                if is_dir { return Ok(entry(folder_id(token), String::new(), true)); }
                let mut entry = entry(file_id(token), token.into(), false);
                let (_, total, etag) = self.download(token, 0, 1, None).await?;
                entry.size = Some(total);
                self.remember(token.into(), entry.clone(), etag)?;
                return Ok(entry);
            }
        }
        let root = if anchor.is_empty() { self.cfg.identity.root_folder.clone() } else { folder_token(anchor)? };
        let mut current = entry(folder_id(&root), String::new(), true);
        for name in path.split('/') {
            if name.is_empty() || matches!(name, "." | "..") { return Err(protocol()); }
            if !current.is_dir { return Err(Error::NotFound("飞书目录".into())); }
            let mut found = self.list_folder(&folder_token(&current.id)?).await?.into_iter().filter(|e| e.name == name);
            current = found.next().ok_or_else(|| Error::NotFound(name.into()))?;
            if found.next().is_some() { return Err(Error::Conflict); }
        }
        Ok(current)
    }
    async fn directory(&self, raw: &str) -> Result<String> {
        if raw.is_empty() || raw == "/" { return Ok(self.cfg.identity.root_folder.clone()); }
        let resolved = self.resolve(raw).await?;
        if !resolved.is_dir { return Err(Error::NotFound("飞书目录".into())); }
        folder_token(&resolved.id)
    }
    pub async fn stat(&self, raw: &str) -> Result<Entry> {
        let mut entry = self.resolve(raw).await?;
        if !entry.is_dir {
            let token = file_token(&entry.id)?;
            let (_, total, etag) = self.download(&token, 0, 1, None).await?;
            entry.size = Some(total);
            self.remember(token, entry.clone(), etag)?;
        }
        Ok(entry)
    }
    async fn list_folder(&self, folder: &str) -> Result<Vec<Entry>> {
        check_token(folder, true)?;
        permissions::require(&self.session.as_ref().ok_or(Error::Unauthorized)?.tokens().await?, &self.cfg.identity.app_id, permissions::LIST)?;
        let mut out = Vec::new();
        let mut page = String::new();
        let mut seen_pages = HashSet::new();
        let mut seen_tokens = HashSet::new();
        loop {
            let mut query = vec![("folder_token", folder), ("page_size", "200")];
            if !page.is_empty() { query.push(("page_token", &page)); }
            let data = self.get("/open-apis/drive/v1/files", &query).await?;
            let listed: Listing = serde_json::from_value(data).map_err(|_| protocol())?;
            for file in listed.files {
                let is_dir = match file.kind.as_str() { "file" => false, "folder" => true, _ => continue };
                check_token(&file.token, false)?;
                if !seen_tokens.insert(file.token.clone()) { continue; }
                let mut e = entry(if is_dir { folder_id(&file.token) } else { file_id(&file.token) }, file.name, is_dir);
                e.mtime = file.modified_time.and_then(|t| t.parse().ok());
                self.remember(file.token, e.clone(), None)?;
                out.push(e);
            }
            if !listed.has_more { break; }
            if folder.is_empty() || listed.next_page_token.is_empty() || !seen_pages.insert(listed.next_page_token.clone()) { return Err(protocol()); }
            page = listed.next_page_token;
        }
        Ok(out)
    }

    async fn download(&self, token: &str, offset: u64, len: u64, expected: Option<u64>) -> Result<(Vec<u8>, u64, Option<String>)> {
        check_token(token, false)?;
        if len == 0 { return Ok((Vec::new(), expected.unwrap_or(0), None)); }
        if len > MAX_RANGE { return Err(Error::Unsupported("feishu_range_too_large")); }
        permissions::require(&self.session.as_ref().ok_or(Error::Unauthorized)?.tokens().await?, &self.cfg.identity.app_id, permissions::DOWNLOAD)?;
        let end = offset.checked_add(len - 1).ok_or_else(protocol)?;
        let _gate = self.rate_guard().await;
        let known_etag = self.known.lock().map_err(|_| protocol())?.get(token).and_then(|k| k.etag.clone());
        let mut req = self.request(Method::GET, &format!("/open-apis/drive/v1/files/{token}/download")).await?
            .header("Range", format!("bytes={offset}-{end}")).header("Accept-Encoding", "identity");
        if let Some(etag) = &known_etag { req = req.header("If-Match", etag); }
        let mut resp = req.send().await.map_err(network)?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED { return Err(Error::Unauthorized); }
        if status == StatusCode::FORBIDDEN {
            return match api_data(resp, &self.cfg.identity.app_id).await { Err(e) => Err(e), Ok(_) => Err(PermissionIssue::new(PermissionKind::Resource, &self.cfg.identity.app_id, &[]).error()) };
        }
        if status == StatusCode::NOT_FOUND { return Err(Error::NotFound("飞书文件".into())); }
        if status == StatusCode::TOO_MANY_REQUESTS { return Err(Error::RateLimited); }
        if status == StatusCode::PRECONDITION_FAILED { return Err(Error::Conflict); }
        if !status.is_success() && status != StatusCode::RANGE_NOT_SATISFIABLE {
            return match api_data(resp, &self.cfg.identity.app_id).await { Err(e) => Err(e), Ok(_) => Err(protocol()) };
        }
        if status == StatusCode::RANGE_NOT_SATISFIABLE {
            let total = resp.headers().get("Content-Range").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("bytes */")).and_then(decimal).ok_or_else(protocol)?;
            if offset < total || expected.is_some_and(|e| e != total) { return Err(protocol()); }
            return Ok((Vec::new(), total, None));
        }
        if let Some(encoding) = resp.headers().get("Content-Encoding")
            && encoding.to_str().ok() != Some("identity") { return Err(protocol()); }
        let etag = resp.headers().get("ETag").and_then(|v| v.to_str().ok()).filter(|v| v.starts_with('"') && v.ends_with('"')).map(str::to_owned);
        if known_etag.is_some() && etag != known_etag { return Err(Error::Conflict); }
        let (total, want, exact) = if status == StatusCode::PARTIAL_CONTENT {
            let range = resp.headers().get("Content-Range").and_then(|v| v.to_str().ok()).ok_or_else(protocol)?;
            let (start, stop, total) = content_range(range)?;
            if start != offset || stop != end.min(total - 1) { return Err(protocol()); }
            (total, stop - start + 1, true)
        } else if status == StatusCode::OK && offset == 0 {
            let total = resp.content_length().ok_or_else(protocol)?;
            (total, total.min(len), total <= len)
        } else if status == StatusCode::OK { return Err(Error::Unsupported("feishu_range_ignored")); }
        else { return Err(Error::Protocol(format!("飞书下载 HTTP {}", status.as_u16()))); };
        if expected.is_some_and(|e| e != total) { return Err(Error::Conflict); }
        if exact && resp.content_length().is_some_and(|n| n != want) { return Err(protocol()); }
        let mut out = Vec::with_capacity(usize::try_from(want).map_err(|_| protocol())?);
        while let Some(chunk) = resp.chunk().await.map_err(network)? {
            let remaining = usize::try_from(want).map_err(|_| protocol())?.saturating_sub(out.len());
            if exact && chunk.len() > remaining { return Err(protocol()); }
            out.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            if !exact && out.len() as u64 == want { break; }
        }
        if out.len() as u64 != want { return Err(protocol()); }
        Ok((out, total, etag))
    }
}

impl RemoteStore for FeishuStore {
    fn capabilities(&self) -> Capabilities {
        Capabilities { read:true, range_read:true, write:self.cfg.writable, delete:self.cfg.writable, create_dir:self.cfg.writable,
            // 公开普通文件 API 没有已确认的原地改名/覆盖字段，不以删除再上传冒充。
            rename:false, random_write:false, search:false }
    }
    async fn effective_capabilities(&self, dir: &str) -> Result<Capabilities> {
        let tokens = self.session.as_ref().ok_or(Error::Unauthorized)?.tokens().await?;
        self.directory(dir).await?;
        let write = self.cfg.writable && permissions::has_any(&tokens, permissions::UPLOAD);
        let delete = self.cfg.writable && permissions::has_any(&tokens, permissions::DELETE);
        let create_dir = self.cfg.writable && permissions::has_any(&tokens, permissions::CREATE_DIR);
        // 公共权限 introspection 的 type 枚举不含 folder，不伪造“目录编辑权限已验证”。
        // 这里按配置和实际 scope 收窄；资源权限仍由每次服务端操作检查，403 不重试。
        let read = permissions::has_any(&tokens, permissions::DOWNLOAD);
        Ok(self.capabilities().narrowed_to(Capabilities { read, range_read:read, write, delete, create_dir, ..Capabilities::read_only() }))
    }
    fn describe(&self) -> String { "飞书普通云盘".into() }
    fn cache_namespace(&self) -> String { self.cache_generation() }
    fn content_version(&self, _id: &str) -> Option<String> { None }
    async fn stat(&self, id: &str) -> Result<Option<Entry>> { FeishuStore::stat(self, id).await.map(Some) }
    async fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        let token = self.directory(dir).await?;
        self.new_generation()?;
        self.list_folder(&token).await
    }
    async fn read_range(&self, id: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        let e = self.resolve(id).await?;
        if e.is_dir { return Err(Error::Unsupported("read_folder")); }
        if len == 0 || e.size.is_some_and(|size| offset >= size) { return Ok(Vec::new()); }
        let token = file_token(&e.id)?;
        let (bytes, total, etag) = self.download(&token, offset, len, e.size).await?;
        let mut e = e; e.size = Some(total); self.remember(token, e, etag)?;
        Ok(bytes)
    }
    async fn write(&self, dir: &str, name: &str, data: &[u8]) -> Result<Entry> {
        self.write_stream(dir, name, data.len() as u64, Box::new(std::io::Cursor::new(data.to_vec()))).await
    }
    async fn write_stream(&self, dir: &str, name: &str, size: u64, mut reader: Box<dyn AsyncRead + Unpin + Send>) -> Result<Entry> {
        if !self.cfg.writable { return Err(Error::Forbidden); }
        permissions::require(&self.session.as_ref().ok_or(Error::Unauthorized)?.tokens().await?, &self.cfg.identity.app_id, permissions::UPLOAD)?;
        check_name(name, false)?;
        let mut folder = self.directory(dir).await?;
        if folder.is_empty() {
            permissions::require(&self.session.as_ref().ok_or(Error::Unauthorized)?.tokens().await?, &self.cfg.identity.app_id, permissions::ROOT_META)?;
            folder = self.get("/open-apis/drive/explorer/v2/root_folder/meta", &[]).await?.get("token").and_then(|v| v.as_str()).ok_or_else(protocol)?.to_owned();
        }
        check_token(&folder, false)?;
        // 上传是创建新 token；同名是冲突，不删除旧文件来实现“覆盖”。
        if self.list_folder(&folder).await?.iter().any(|e| e.name == name) { return Err(Error::Conflict); }
        let prepared = self.mutation("/open-apis/drive/v1/files/upload_prepare", &serde_json::json!({"file_name":name,"parent_type":"explorer","parent_node":folder,"size":size})).await?;
        let upload_id = prepared.get("upload_id").and_then(|v| v.as_str()).ok_or_else(protocol)?;
        let block_size = prepared.get("block_size").and_then(|v| v.as_u64()).ok_or_else(protocol)?;
        let block_num = prepared.get("block_num").and_then(|v| v.as_u64()).ok_or_else(protocol)?;
        if block_size != BLOCK_SIZE || block_num != size.div_ceil(BLOCK_SIZE) { return Err(protocol()); }
        for seq in 0..block_num {
            let want = (size - seq * BLOCK_SIZE).min(BLOCK_SIZE);
            let mut block = vec![0; want as usize];
            reader.read_exact(&mut block).await?;
            let form = reqwest::multipart::Form::new().text("upload_id", upload_id.to_owned()).text("seq", seq.to_string()).text("size", want.to_string())
                .part("file", reqwest::multipart::Part::bytes(block).file_name("block").mime_str("application/octet-stream").map_err(network)?);
            let _gate = self.rate_guard().await;
            let resp = self.request(Method::POST, "/open-apis/drive/v1/files/upload_part").await?.multipart(form).send().await.map_err(|_| Error::Uncertain("feishu_upload_part"))?;
            mutation_data(resp, &self.cfg.identity.app_id).await?;
        }
        let mut extra = [0];
        if reader.read(&mut extra).await? != 0 { return Err(Error::Protocol("上传流超过声明长度".into())); }
        let done = self.mutation("/open-apis/drive/v1/files/upload_finish", &serde_json::json!({"upload_id":upload_id,"block_num":block_num})).await?;
        let token = done.get("file_token").and_then(|v| v.as_str()).ok_or(Error::Uncertain("feishu_upload_finish"))?;
        check_token(token, false)?;
        let mut e = entry(file_id(token), name.into(), false); e.size = Some(size);
        self.remember(token.into(), e.clone(), None)?; self.new_generation()?;
        Ok(e)
    }
    async fn create_dir(&self, parent: &str, name: &str) -> Result<Entry> {
        if !self.cfg.writable { return Err(Error::Forbidden); }
        permissions::require(&self.session.as_ref().ok_or(Error::Unauthorized)?.tokens().await?, &self.cfg.identity.app_id, permissions::CREATE_DIR)?;
        check_name(name, true)?;
        let folder = self.directory(parent).await?;
        if self.list_folder(&folder).await?.iter().any(|e| e.name == name) { return Err(Error::Conflict); }
        let result = self.mutation("/open-apis/drive/v1/files/create_folder", &serde_json::json!({"folder_token":folder,"name":name})).await?;
        let token = result.get("token").and_then(|v| v.as_str()).ok_or(Error::Uncertain("feishu_create_folder"))?;
        check_token(token, false)?;
        let e = entry(folder_id(token), name.into(), true); self.remember(token.into(), e.clone(), None)?; self.new_generation()?; Ok(e)
    }
    async fn delete(&self, id: &str) -> Result<()> {
        if !self.cfg.writable { return Err(Error::Forbidden); }
        permissions::require(&self.session.as_ref().ok_or(Error::Unauthorized)?.tokens().await?, &self.cfg.identity.app_id, permissions::DELETE)?;
        let e = self.resolve(id).await?;
        let token = if e.is_dir { folder_token(&e.id)? } else { file_token(&e.id)? };
        if token.is_empty() || token == self.cfg.identity.root_folder { return Err(Error::Unsupported("delete_root")); }
        let data = {
            let _gate = self.rate_guard().await;
            let resp = self.request(Method::DELETE, &format!("/open-apis/drive/v1/files/{token}")).await?
                .query(&[("type", if e.is_dir { "folder" } else { "file" })]).send().await.map_err(|_| Error::Uncertain("feishu_delete"))?;
            mutation_data(resp, &self.cfg.identity.app_id).await?
        };
        if e.is_dir {
            let task = data.get("task_id").and_then(|v| v.as_str()).ok_or(Error::Uncertain("feishu_delete_folder"))?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            loop {
                let data = self.get("/open-apis/drive/v1/files/task_check", &[("task_id", task)]).await.map_err(|_| Error::Uncertain("feishu_delete_folder"))?;
                match data.get("status").and_then(|v| v.as_str()) {
                    Some("success") => break,
                    Some("fail") => return Err(Error::Protocol("飞书文件夹删除失败".into())),
                    Some("process") if tokio::time::Instant::now() < deadline => tokio::time::sleep(Duration::from_secs(1)).await,
                    _ => return Err(Error::Uncertain("feishu_delete_folder")),
                }
            }
        }
        self.known.lock().map_err(|_| protocol())?.remove(&token); self.new_generation()?; Ok(())
    }
}
#[derive(Deserialize)]
struct Listing { files: Vec<Listed>, #[serde(default)] has_more: bool, #[serde(default)] next_page_token: String }
#[derive(Deserialize)]
struct Listed { token:String, name:String, #[serde(rename="type")] kind:String, modified_time:Option<String> }
fn entry(id: String, name: String, is_dir: bool) -> Entry { Entry { id, name, is_dir, size:None, mtime:None, etag:None, thumb:None, media_tab:None } }
fn file_id(token: &str) -> String { format!("fs:file:{token}") }
fn folder_id(token: &str) -> String { if token.is_empty() { String::new() } else { format!("fs:folder:{token}") } }
fn parse_id(raw: &str) -> Result<Option<(bool, &str)>> {
    let parsed = if let Some(t) = raw.strip_prefix("fs:file:") { Some((false, t)) } else { raw.strip_prefix("fs:folder:").map(|t| (true,t)) };
    if let Some((_,t)) = parsed { check_token(t, false)?; }
    Ok(parsed)
}
fn file_token(id: &str) -> Result<String> { match parse_id(id.trim_start_matches('/'))? { Some((false,t)) => Ok(t.into()), _ => Err(protocol()) } }
fn folder_token(id: &str) -> Result<String> { if id.is_empty() { return Ok(String::new()); } match parse_id(id.trim_start_matches('/'))? { Some((true,t)) => Ok(t.into()), _ => Err(protocol()) } }
fn check_token(t: &str, allow_empty: bool) -> Result<()> { if (t.is_empty() && !allow_empty) || t.len()>256 || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b==b'_' || b==b'-') { return Err(protocol()); } Ok(()) }
fn check_name(name: &str, folder: bool) -> Result<()> { if name.is_empty() || matches!(name,"."|"..") || name.chars().any(|c| c.is_control() || matches!(c,'/'|'\\')) || if folder { name.len()>256 } else { name.chars().count()>250 } { return Err(protocol()); } Ok(()) }
fn decimal(s: &str) -> Option<u64> { if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) { None } else { s.parse().ok() } }
fn content_range(s: &str) -> Result<(u64,u64,u64)> {
    let (range,total) = s.strip_prefix("bytes ").and_then(|s| s.split_once('/')).ok_or_else(protocol)?;
    let (start,end) = range.split_once('-').ok_or_else(protocol)?;
    let (start,end,total) = (decimal(start).ok_or_else(protocol)?,decimal(end).ok_or_else(protocol)?,decimal(total).ok_or_else(protocol)?);
    if start>end || end>=total { return Err(protocol()); } Ok((start,end,total))
}
async fn mutation_data(resp: Response, app_id: &str) -> Result<serde_json::Value> {
    api_data(resp, app_id).await.map_err(|e| match e { Error::Network(_) => Error::Uncertain("feishu_write"), Error::Protocol(_) => Error::Uncertain("feishu_write_response"), other => other })
}
