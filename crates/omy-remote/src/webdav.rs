//! WebDAV 驱动。
//!
//! # 为什么 WebDAV 是首选
//!
//! 一个驱动覆盖 NAS、Nextcloud、坚果云，以及所有被 AList / CloudDrive2 /
//! LitePan 中转出来的云盘——光鸭本身也在其中。而厂商私有 API 的成本不在
//! 于写，在于**写完之后一直要跟**：接口变了不会有人通知你，只会收到用户
//! 报障。RFC 4918 冻结了二十年。
//!
//! # 读取根本不需要「WebDAV 客户端」
//!
//! 这是它最适合 omy 的地方：
//!
//! - **列目录**用 `PROPFIND`（XML），交给 `reqwest_dav`；
//! - **读文件就是普通 HTTP GET**，`Range: bytes=a-b` 直接可用。
//!
//! 也就是说流式播放这条最关键的链路是白送的，不像云盘私有 API 那样
//! 还要先换直链、再处理直链过期。
//!
//! # 但不要假设「标准协议就没有差异」
//!
//! rclone 的 WebDAV 后端维护了 8 个 `vendor` 分支，这本身就是证据。
//! 我们用到的子集小得多（列目录 + Range 读 + 整文件写），但仍保留
//! [`Vendor`]，把差异集中在一处而不是散落到调用点。

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use reqwest::header::{
    ACCEPT_ENCODING, ALLOW, AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ETAG,
    HeaderMap, HeaderValue, IF_MATCH, IF_UNMODIFIED_SINCE, LAST_MODIFIED, RANGE,
};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use tokio_util::io::ReaderStream;

use crate::store::{Entry, OnExisting, RemoteStore};
use crate::{Capabilities, Error, Result};

/// 路径**段**的百分号编码集合（段间的 `/` 在调用前已 split，不参与编码）。
///
/// 为什么不能直接用 `NON_ALPHANUMERIC`：它只放行 `A-Za-z0-9`，连
/// `.` `-` `_` `~` 都编码，于是 `movie.mkv.omy` 会变成 `movie%2Emkv%2Eomy`。
/// RFC 3986 虽允许服务端把 `%2E` 解回 `.`，但坚果云等部分服务端 / 网关会把
/// `%2E` 当成文件名字面量直接 404——而扩展名在文件名里无处不在，这个兼容性
/// 必须在客户端保证。这里以 `CONTROLS`（控制字符，非 ASCII 的 UTF-8 字节由
/// `utf8_percent_encode` 无条件编码）为底，只追加真正会改变 URL 语义、必须
/// 转义的 ASCII 标点，保留 unreserved 字符（含 `.` `-` `_` `~`）与 path 子
/// 分界符（`: @ ! $ & ' ( ) * + , ; =`）。
const PATH_SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'%')
    .add(b'[')
    .add(b']')
    .add(b'^')
    .add(b'|')
    .add(b'\\');

/// 服务端厂商。用于吸收「标准之上」的现实差异。
///
/// 先只区分 `Generic`：我们用到的子集在各家基本一致，预先写八套分支
/// 只会是负担——rclone 那些分支有一半是为修改时间、哈希、分块上传
/// 准备的，而这些我们都不用。等真实服务端暴露问题再加。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Vendor {
    /// 按 RFC 4918 的通用实现。
    #[default]
    Generic,
    /// Nextcloud / ownCloud 系。
    Nextcloud,
}

/// 连接配置。
#[derive(Debug, Clone)]
pub struct WebDavConfig {
    /// 服务端根 URL，如 `https://example.com/remote.php/dav/files/me/`。
    pub base_url: String,
    /// 用户名。匿名访问时留空。
    pub username: String,
    /// 密码或应用专用密码。
    pub password: String,
    /// 厂商。
    pub vendor: Vendor,
    /// 是否允许写。
    ///
    /// 由用户在添加位置时选择：同一个账号既可以挂成可写，也可以刻意
    /// 挂成只读以防误操作。声明为只读时驱动**不会**发出任何写请求。
    pub writable: bool,
    /// 网络多久没有任何进展就放弃。
    ///
    /// 不是整个请求的总时限：按总时限算的话，10 Mbps 上行只传得完三十几兆，
    /// 再大的文件怎么重试都会失败。
    pub timeout: Duration,
}

impl Default for WebDavConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            username: String::new(),
            password: String::new(),
            vendor: Vendor::Generic,
            writable: false,
            timeout: Duration::from_secs(30),
        }
    }
}

impl WebDavConfig {
    /// 密码与未加密的文件会不会以明文经过网络。
    ///
    /// 本机地址不算：数据不出这台电脑，挂载网盘的本地工具多半就是这种地址。
    #[must_use]
    pub fn sends_in_clear(&self) -> bool {
        let Ok(url) = reqwest::Url::parse(&self.base_url) else { return false };
        let host = url.host_str().unwrap_or_default();
        let ip = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>();
        let local = host == "localhost" || ip.is_ok_and(|ip| ip.is_loopback());
        url.scheme() == "http" && !local
    }
}

/// 内容发完之后等服务端答复的最长时间。
///
/// 聚合盘要先把收到的文件转存到后面的网盘才答复，几个 GB 要好几分钟，
/// 这段时间连接上没有任何数据，不能按「没有进展」判失败。
const COMMIT_TIMEOUT: Duration = Duration::from_secs(600);

/// WebDAV 存储。
pub struct WebDavStore {
    cfg: WebDavConfig,
    http: reqwest::Client,
    /// 上传与改名专用，不带读超时：reqwest 的读超时从发请求那一刻就开始算，
    /// 上传还没发完就会触发。由 [`WebDavStore::put`] 自己盯着进度。
    slow: reqwest::Client,
    dav: reqwest_dav::Client,
    /// 最近一次列目录时各文件的版本（ETag 或修改时间），见
    /// [`RemoteStore::content_version`]。键是 [`normalize`] 过的路径。
    versions: Mutex<HashMap<String, String>>,
}

impl std::fmt::Debug for WebDavStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 不打印 cfg：里面有密码。日志里出现一次明文密码就等于泄露，
        // 而 Debug 很容易被顺手塞进错误信息
        f.debug_struct("WebDavStore")
            .field("base_url", &self.cfg.base_url)
            .finish_non_exhaustive()
    }
}

impl WebDavStore {
    /// 建连时用的配置。
    ///
    /// 持久化时要把这些字段写回配置文件，所以必须能读回来。
    ///
    /// 返回引用而非克隆：`WebDavConfig` 里有密码，多一份克隆就多一处
    /// 可能被遗留在内存里的明文。调用方只取自己要的字段。
    #[must_use]
    pub fn config(&self) -> &WebDavConfig {
        &self.cfg
    }

    /// 建立连接（不发请求，仅构造客户端）。
    ///
    /// # Errors
    ///
    /// URL 非法或 TLS 初始化失败时返回。
    pub fn new(cfg: WebDavConfig) -> Result<Self> {
        // 自己校验 URL：reqwest_dav 的 ClientBuilder 只是存下字符串，
        // 构造阶段不发请求，所以 "not a url" 这种也能建成功，直到第一次
        // 浏览才报一个语焉不详的网络错误。
        //
        // 对用户来说差别很大：地址输错时应当在「添加位置」那一步就说
        // 「这不是一个合法的地址」，而不是加完之后点进去才失败。
        // 恢复配置时也靠这个把坏记录跳过。
        let parsed = url::Url::parse(&cfg.base_url)
            .map_err(|e| Error::Protocol(format!("地址无法解析：{e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(Error::Protocol(format!(
                "地址必须以 http:// 或 https:// 开头，实际是 {}://",
                parsed.scheme()
            )));
        }
        if !parsed.has_host() {
            return Err(Error::Protocol(String::from("地址里没有主机名")));
        }

        let builder = || {
            let b = reqwest::Client::builder()
            .connect_timeout(cfg.timeout)
            // 跟随重定向时 reqwest 会丢掉 Authorization 头（这是正确的
            // 安全行为：不该把凭据发给未知主机）。部分服务端读取时会 302
            // 到另一个域，届时表现为 401——rclone 专门为此有个
            // auth_redirect 选项。这里先保持默认的安全行为。
            ;
            // 本机地址不走代理，理由见 `is_loopback_host`
            if is_loopback_host(&parsed) { b.no_proxy() } else { b }
        };
        let build = |b: reqwest::ClientBuilder| {
            b.build().map_err(|e| Error::Network(e.to_string()))
        };
        let http = build(builder().read_timeout(cfg.timeout))?;
        let slow = build(builder())?;

        let mut b = reqwest_dav::ClientBuilder::new().set_host(cfg.base_url.clone());
        if !cfg.username.is_empty() {
            b = b.set_auth(reqwest_dav::Auth::Basic(
                cfg.username.clone(),
                cfg.password.clone(),
            ));
        }
        // 列目录那条链路也必须用同一个客户端，否则代理策略只对 GET 生效，
        // 而 PROPFIND 仍旧走代理——那才是实际踩到的现象（见 map_dav_err
        // 上方注释里记的 502）。
        b = b.set_agent(http.clone());
        let dav = b.build().map_err(|e| Error::Network(e.to_string()))?;

        Ok(Self { cfg, http, slow, dav, versions: Mutex::default() })
    }

    /// 把条目 id（相对路径）拼成绝对 URL。
    ///
    /// 路径里的中文、空格必须百分号编码，否则部分服务端直接 400。
    /// 但 `/` 不能编码——它是路径分隔符，编码后会变成文件名的一部分。
    fn url_for(&self, id: &str) -> String {
        let base = self.cfg.base_url.trim_end_matches('/');
        let rel = id.trim_start_matches('/');
        if rel.is_empty() {
            return format!("{base}/");
        }
        let encoded = encode_path(rel);
        format!("{base}/{encoded}")
    }

    /// href 是服务器 URL 路径，Entry.id 则必须相对于位置根；否则 /dav 会拼两次。
    fn id_from_href(&self, href: &str) -> Result<String> {
        let mut base = url::Url::parse(&self.cfg.base_url)
            .map_err(|e| Error::Protocol(format!("地址无法解析：{e}")))?;
        let root = percent_decode(base.path()).trim_end_matches('/').to_owned();
        // 根配置常省略末尾斜杠，相对 href 仍应在这个目录内解析。
        base.set_path(&format!("{}/", base.path().trim_end_matches('/')));
        let target = base
            .join(href)
            .map_err(|e| Error::Protocol(format!("href 无法解析：{e}")))?;
        if target.origin() != base.origin() {
            return Err(Error::Protocol("href 指向其它服务器".into()));
        }
        let path = percent_decode(target.path());
        let rel = path
            .strip_prefix(&root)
            .filter(|p| p.is_empty() || p.starts_with('/'))
            .ok_or_else(|| Error::Protocol("href 不在配置的位置根目录内".into()))?;
        Ok(if rel.is_empty() {
            "/".into()
        } else {
            rel.to_owned()
        })
    }

    /// 认证头。空用户名时不加。
    fn auth_header(&self) -> Option<HeaderValue> {
        if self.cfg.username.is_empty() {
            return None;
        }
        // 不引入 base64 依赖：Basic 认证的编码就这几行
        let raw = format!("{}:{}", self.cfg.username, self.cfg.password);
        let encoded = base64_encode(raw.as_bytes());
        HeaderValue::from_str(&format!("Basic {encoded}")).ok()
    }

    /// 下载完整文件，并从同一个 GET 响应取得冲突检测标识。
    ///
    /// 外部编辑不能先下载再另发 HEAD：两次请求之间远端可能变化，导致旧内容配上
    /// 新版本基线。GET 响应体与它携带的 ETag/Last-Modified 属于同一版本。
    pub async fn read_with_revision(&self, id: &str) -> Result<(Vec<u8>, Option<String>)> {
        let mut req = self.http.get(self.url_for(id));
        if let Some(a) = self.auth_header() {
            req = req.header(AUTHORIZATION, a);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| Error::Network(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(Self::map_status(resp.status(), id));
        }
        let revision = revision_of(resp.headers());
        let body = resp
            .bytes()
            .await
            .map_err(|e| Error::Network(e.to_string()))?;
        Ok((body.to_vec(), revision))
    }
    /// 远端仍是上次同步的那一份时才覆盖，返回新的版本标识。
    ///
    /// 这条接口只给外部编辑同步使用。
    ///
    /// 不能只靠 `If-Match`：不少服务端（Go 官方 WebDAV 库就是）根本不看这个头，
    /// 照样覆盖并返回成功，另一台设备刚改的内容就没了。所以写之前自己先核对一遍，
    /// `If-Match` 只用来挡住核对与写入之间那一小段时间。
    ///
    /// 版本号对不上也未必真有人改过：上次传完还没来得及记下新版本就被系统结束，
    /// 或者服务端换了版本号的写法。这时下载内容来定夺，`known` 回答「这份内容是不是
    /// 我们已经知道、可以覆盖的」，参数为 `None` 表示远端文件不见了。
    ///
    /// `expected` 为 `None`（没有可用的版本号）时直接比较内容，绝不无条件覆盖。
    ///
    /// # Errors
    ///
    /// 远端有我们不知道的内容时返回 [`Error::Conflict`]。
    pub async fn replace_if_unchanged(
        &self,
        id: &str,
        data: &[u8],
        expected: Option<&str>,
        known: impl Fn(Option<&[u8]>) -> bool,
    ) -> Result<Option<String>> {
        if !self.cfg.writable {
            return Err(Error::Unsupported("write"));
        }
        if let Some(rev) = expected
            && self.still_at(id, rev).await?
        {
            match self.put_if(id, data, Some(rev)).await {
                Err(Error::Conflict) => {}
                done => return done,
            }
        }
        let (remote, revision) = match self.read_with_revision(id).await {
            Ok((bytes, revision)) => (Some(bytes), revision),
            Err(Error::NotFound(_)) => (None, None),
            Err(e) => return Err(e),
        };
        if remote.as_deref() == Some(data) {
            return Ok(revision);
        }
        if !known(remote.as_deref()) {
            return Err(Error::Conflict);
        }
        self.put_if(id, data, revision.as_deref()).await
    }

    /// 远端当前版本是不是 `expected`。文件不见了也算不是。
    async fn still_at(&self, id: &str, expected: &str) -> Result<bool> {
        let mut req = self.http.head(self.url_for(id));
        if let Some(a) = self.auth_header() {
            req = req.header(AUTHORIZATION, a);
        }
        let resp = req.send().await.map_err(|e| Error::Network(e.to_string()))?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !resp.status().is_success() {
            return Err(Self::map_status(resp.status(), id));
        }
        // 按 expected 的种类取对应的头：服务端可能同时给两种，拿 ETag 去比
        // Last-Modified 会把没变的文件判成冲突
        let header = |name| resp.headers().get(name).and_then(|v| v.to_str().ok());
        Ok(match expected.split_once(':') {
            // 同一份内容在 GET 与 HEAD 上可能一个是强校验、一个是弱校验
            Some(("etag", tag)) => header(ETAG)
                .is_some_and(|now| now.trim_start_matches("W/") == tag.trim_start_matches("W/")),
            Some(("mtime", at)) => header(LAST_MODIFIED) == Some(at),
            _ => false,
        })
    }

    /// 流式 PUT，返回成功的响应。所有上传都走这里。
    ///
    /// Content-Length 只是传输上限：HTTP 栈会截断过长的流，且服务端可能提前
    /// 回成功。必须自己验证源 EOF，再允许最后一个字节进入请求体。
    ///
    /// # Errors
    ///
    /// 前提条件不成立时返回 [`Error::Conflict`]；源的长度与声明不符、网络长时间
    /// 没有进展时返回。
    async fn put(
        &self,
        id: &str,
        size: u64,
        mut reader: Box<dyn AsyncRead + Unpin + Send>,
        precondition: Option<(reqwest::header::HeaderName, &str)>,
    ) -> Result<reqwest::Response> {
        self.forget_version(id);
        if size == 0 {
            let mut byte = [0u8; 1];
            if reader.read(&mut byte).await? != 0 {
                return Err(Error::Protocol("上传源超过声明长度".into()));
            }
        }
        let progress = Arc::new(UploadProgress::new(size == 0));
        let body = reqwest::Body::wrap_stream(ReaderStream::new(ExactUploadReader {
            inner: reader,
            remaining: size,
            last: None,
            progress: Arc::clone(&progress),
        }));
        let mut req =
            self.slow.put(self.url_for(id)).header(CONTENT_LENGTH, size).body(body);
        if let Some(a) = self.auth_header() {
            req = req.header(AUTHORIZATION, a);
        }
        if let Some((name, value)) = precondition {
            req = req.header(name, value);
        }

        let send = req.send();
        tokio::pin!(send);
        let mut tick = tokio::time::interval(self.cfg.timeout.div_f32(4.0).max(Duration::from_millis(10)));
        let resp = loop {
            tokio::select! {
                r = &mut send => break r.map_err(|e| Error::Network(e.to_string()))?,
                _ = tick.tick() => {
                    if progress.stalled(self.cfg.timeout) {
                        return Err(Error::Network("服务端长时间没有响应".into()));
                    }
                }
            }
        };
        if resp.status() == StatusCode::PRECONDITION_FAILED {
            return Err(Error::Conflict);
        }
        if !resp.status().is_success() {
            return Err(Self::map_status(resp.status(), id));
        }
        if !progress.finished() {
            return Err(Error::Protocol("服务端在上传源完整发送前返回成功".into()));
        }
        Ok(resp)
    }

    /// 带前提条件的 PUT。前提不成立时返回 [`Error::Conflict`]。
    async fn put_if(&self, id: &str, data: &[u8], rev: Option<&str>) -> Result<Option<String>> {
        let precondition = match rev.and_then(|r| r.split_once(':')) {
            // 弱校验的 ETag 按协议不能用于 If-Match，发了必定 412
            Some(("etag", tag)) if !tag.starts_with("W/") => Some((IF_MATCH, tag)),
            Some(("mtime", at)) => Some((IF_UNMODIFIED_SINCE, at)),
            _ => None,
        };
        let body = Box::new(std::io::Cursor::new(data.to_vec()));
        let resp = self.put(id, data.len() as u64, body, precondition).await?;
        // 只认这次响应自己带的版本号。再发一次 HEAD 去问的话，中间若有别的设备
        // 写入，会把对方的版本当成我们的，下次同步就把它盖掉。没带就留空，
        // 下次同步按内容核对
        Ok(revision_of(resp.headers()))
    }

    /// 发一次 PROPFIND，原样返回服务端给的条目。`depth` 为 1 时含目录自身。
    async fn propfind(&self, id: &str, depth: u32) -> Result<Vec<Entry>> {
        let path = if id.is_empty() { "/" } else { id };
        let items = self
            .dav
            .list(&encode_path(path), reqwest_dav::Depth::Number(i64::from(depth)))
            .await
            .map_err(map_dav_err)?;
        let entries: Vec<Entry> = items
            .into_iter()
            .map(|it| {
                let (href, is_dir, size, mtime, etag) = match it {
                    reqwest_dav::list_cmd::ListEntity::File(f) => (
                        f.href,
                        false,
                        u64::try_from(f.content_length).ok(),
                        f.last_modified.timestamp(),
                        f.tag.filter(|s| !s.is_empty()),
                    ),
                    reqwest_dav::list_cmd::ListEntity::Folder(d) => {
                        (d.href, true, None, d.last_modified.timestamp(), None)
                    }
                };
                let id = self.id_from_href(&href)?;
                Ok(Entry {
                    name: basename(&id),
                    id,
                    is_dir,
                    size,
                    mtime: Some(mtime),
                    etag,
                    // WebDAV 没有「随目录列举一起送来的缩略图」这个概念
                    thumb: None,
                    media_tab: None,
                })
            })
            .collect::<Result<_>>()?;
        if let Ok(mut versions) = self.versions.lock() {
            for e in entries.iter().filter(|e| !e.is_dir) {
                let version = match (&e.etag, e.mtime) {
                    (Some(tag), _) => format!("@{tag}"),
                    (None, Some(at)) => format!("@{at}"),
                    (None, None) => continue,
                };
                versions.insert(normalize(&e.id), version);
            }
        }
        Ok(entries)
    }

    /// 我们自己改了这个文件，之前记下的版本不再算数。
    fn forget_version(&self, id: &str) {
        if let Ok(mut versions) = self.versions.lock() {
            versions.remove(&normalize(id));
        }
    }

    /// 目录里一个不存在的名字支持哪些方法。服务端没有说清时返回 `None`。
    async fn creatable_in(
        &self,
        dir_id: &str,
    ) -> Result<Option<std::collections::HashSet<String>>> {
        // 用上传的临时名格式：即使服务端把它记进日志或缓存，也看得出是 omy 的
        let probe = join(dir_id, &format!(".omy-upload-probe-{:x}", std::process::id()));
        let mut req = self.http.request(reqwest::Method::OPTIONS, self.url_for(&probe));
        if let Some(a) = self.auth_header() {
            req = req.header(AUTHORIZATION, a);
        }
        let resp = req.send().await.map_err(|e| Error::Network(e.to_string()))?;
        Ok(if resp.status().is_success() { allowed_methods(&resp) } else { None })
    }

    /// 把 HTTP 状态映射为分类错误。
    ///
    /// 界面对不同原因的处理完全不同：401 要弹登录，429 要退避重试，
    /// 404 要提示文件可能已被别处删掉。混成一个「操作失败」的话，
    /// 用户不知道下一步该干什么。
    fn map_status(status: StatusCode, what: &str) -> Error {
        match status {
            StatusCode::UNAUTHORIZED => Error::Unauthorized,
            StatusCode::FORBIDDEN => Error::Forbidden,
            StatusCode::NOT_FOUND => Error::NotFound(what.to_owned()),
            StatusCode::TOO_MANY_REQUESTS => Error::RateLimited,
            s if s.is_server_error() => Error::Network(format!("{what}: HTTP {s}")),
            s => Error::Protocol(format!("{what}: HTTP {s}")),
        }
    }
}

impl RemoteStore for WebDavStore {
    fn capabilities(&self) -> Capabilities {
        if self.cfg.writable {
            Capabilities::cloud_writable()
        } else {
            Capabilities::read_only()
        }
    }

    async fn effective_capabilities(&self, dir_id: &str) -> Result<Capabilities> {
        let upper = self.capabilities();
        if !upper.write {
            return Ok(upper);
        }

        let mut req = self
            .http
            .request(reqwest::Method::OPTIONS, self.url_for(dir_id));
        if let Some(a) = self.auth_header() {
            req = req.header(AUTHORIZATION, a);
        }
        // 只有明确“不支持 OPTIONS”才兼容回退；断线不能被解释为已确认可写。
        let resp = req
            .send()
            .await
            .map_err(|e| Error::Network(e.to_string()))?;
        if matches!(
            resp.status(),
            StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
        ) {
            return Ok(upper);
        }
        if !resp.status().is_success() {
            return Err(Self::map_status(resp.status(), dir_id));
        }
        let Some(allowed) = allowed_methods(&resp) else {
            return Ok(upper);
        };
        // 目录自己列不出 PUT 与 MKCOL 很正常：对一个已经存在的目录，这两个方法
        // 本来就不适用，Go 官方 WebDAV 库（AList、rclone 等都基于它）就不列。
        // 真正要问的是「能不能在里面新建」，所以再问一个不存在的子路径
        let creatable = if allowed.contains("PUT") && allowed.contains("MKCOL") {
            None
        } else {
            self.creatable_in(dir_id).await?
        };
        let can = |method: &str| {
            allowed.contains(method) || creatable.as_ref().is_some_and(|m| m.contains(method))
        };
        Ok(Capabilities {
            write: upper.write && can("PUT"),
            delete: upper.delete && can("DELETE"),
            rename: upper.rename && can("MOVE"),
            create_dir: upper.create_dir && can("MKCOL"),
            ..upper
        })
    }

    fn describe(&self) -> String {
        format!("webdav:{}", self.cfg.base_url)
    }

    fn content_version(&self, id: &str) -> Option<String> {
        self.versions.lock().ok()?.get(&normalize(id)).cloned()
    }

    async fn list(&self, dir_id: &str) -> Result<Vec<Entry>> {
        let base = normalize(dir_id);
        let mut out = self.propfind(dir_id, 1).await?;
        // PROPFIND Depth:1 会把目录自身也列出来，跳过它，
        // 否则每进一层目录都会多出一个指向自己的条目
        out.retain(|e| normalize(&e.id) != base);
        // 顺序要稳定：目录在前，同类按名字。服务端返回顺序不保证，
        // 每次刷新都变的话网格视图会跳
        out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
        Ok(out)
    }

    async fn read_range(&self, id: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = offset
            .checked_add(len - 1)
            .ok_or_else(|| Error::Protocol("Range 区间溢出".into()))?;
        usize::try_from(len)
            .ok()
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or_else(|| Error::Protocol("Range 长度无法在本机表示".into()))?;

        let mut headers = HeaderMap::new();
        if let Some(a) = self.auth_header() {
            headers.insert(AUTHORIZATION, a);
        }
        let Ok(rv) = HeaderValue::from_str(&format!("bytes={offset}-{end}")) else {
            return Err(Error::Protocol(String::from("非法的 Range 区间")));
        };
        headers.insert(RANGE, rv);
        // Range 指向原始文件字节，压缩传输会改变偏移语义。
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));

        let mut resp = self
            .http
            .get(self.url_for(id))
            .headers(headers)
            .send()
            .await
            .map_err(|e| Error::Network(e.to_string()))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(Self::map_status(status, id));
        }

        if resp
            .headers()
            .get(CONTENT_ENCODING)
            .is_some_and(|v| v != "identity")
        {
            return Err(Error::Protocol("Range 响应不能使用内容编码".into()));
        }
        let partial = status == StatusCode::PARTIAL_CONTENT;
        let expected = match status {
            StatusCode::PARTIAL_CONTENT => {
                let value = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| Error::Protocol("206 响应缺少 Content-Range".into()))?;
                let expected = range_response_len(value, offset, end)?;
                if resp.content_length().is_some_and(|n| n != expected) {
                    return Err(Error::Protocol(
                        "Content-Length 与 Content-Range 不符".into(),
                    ));
                }
                expected
            }
            StatusCode::OK => {
                if resp.headers().contains_key(CONTENT_RANGE) {
                    return Err(Error::Protocol("200 响应含有 Content-Range".into()));
                }
                // 丢弃 offset 字节虽然省内存，但一次尾部 seek 仍要下载整个前缀。
                // 只兼容起点为零的探测读取，随机读取必须明确拒绝而不能偷偷全量扫描。
                if offset != 0 {
                    return Err(Error::Unsupported("range_read"));
                }
                resp.content_length().map_or(len, |n| n.min(len))
            }
            _ => return Err(Error::Protocol(format!("Range 请求返回 HTTP {status}"))),
        };
        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| Error::Network(e.to_string()))?
        {
            let remaining = expected - body.len() as u64;
            if partial && chunk.len() as u64 > remaining {
                return Err(Error::Protocol("206 响应体超过声明的区间".into()));
            }
            let take = chunk.len().min(remaining as usize);
            body.try_reserve(take)
                .map_err(|_| Error::Protocol("Range 缓冲区无法分配".into()))?;
            body.extend_from_slice(&chunk[..take]);
            if !partial && body.len() as u64 == expected {
                // 不等待整文件 EOF；drop 响应会终止剩余传输。
                return Ok(body);
            }
        }
        if (partial || resp.content_length().is_some()) && body.len() as u64 != expected {
            return Err(Error::Protocol("Range 响应体不完整".into()));
        }
        Ok(body)
    }

    fn child_id(&self, dir_id: &str, name: &str) -> Option<String> {
        Some(join(dir_id, name))
    }

    async fn write(&self, dir_id: &str, name: &str, data: &[u8]) -> Result<Entry> {
        let body = Box::new(std::io::Cursor::new(data.to_vec()));
        self.write_stream(dir_id, name, data.len() as u64, body).await
    }

    async fn write_stream(
        &self,
        dir_id: &str,
        name: &str,
        size: u64,
        reader: Box<dyn AsyncRead + Unpin + Send>,
    ) -> Result<Entry> {
        if !self.cfg.writable {
            return Err(Error::Unsupported("write"));
        }
        let path = join(dir_id, name);
        self.put(&path, size, reader, None).await?;
        Ok(Entry {
            id: path,
            name: name.to_owned(),
            is_dir: false,
            size: Some(size),
            mtime: None,
            etag: None,
            thumb: None,
            media_tab: None,
        })
    }

    async fn delete(&self, id: &str) -> Result<()> {
        if !self.cfg.writable {
            return Err(Error::Unsupported("delete"));
        }
        self.dav.delete(&encode_path(id)).await.map_err(map_dav_err)
    }

    async fn lookup(&self, dir_id: &str, name: &str) -> Result<Option<Entry>> {
        let id = join(dir_id, name);
        match self.propfind(&id, 0).await {
            // Depth 0 只返回它自己
            Ok(found) => Ok(found.into_iter().next().map(|e| Entry { name: name.to_owned(), id, ..e })),
            Err(Error::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn rename(&self, id: &str, new_name: &str, existing: OnExisting) -> Result<()> {
        if !self.cfg.writable {
            return Err(Error::Unsupported("rename"));
        }
        let target = join(&dirname(id), new_name);
        self.forget_version(id);
        self.forget_version(&target);
        // reqwest_dav 的 mv 不带 Overwrite，而协议规定没有这个头就是「覆盖」。
        // 上传前虽然问过，中间那段时间别的设备仍可能放上一个同名文件
        // 有些服务端的改名是整份复制，大文件要很久才答复
        let mut req = self
            .slow
            .request(
                reqwest::Method::from_bytes(b"MOVE")
                    .map_err(|e| Error::Protocol(e.to_string()))?,
                self.url_for(id),
            )
            .timeout(COMMIT_TIMEOUT)
            .header("Destination", self.url_for(&target))
            .header("Overwrite", if existing == OnExisting::Replace { "T" } else { "F" });
        if let Some(a) = self.auth_header() {
            req = req.header(AUTHORIZATION, a);
        }
        let resp = req.send().await.map_err(|e| Error::Network(e.to_string()))?;
        if resp.status() == StatusCode::PRECONDITION_FAILED {
            return Err(Error::AlreadyExists(new_name.to_owned()));
        }
        if !resp.status().is_success() {
            return Err(Self::map_status(resp.status(), id));
        }
        Ok(())
    }

    async fn create_dir(&self, parent_id: &str, name: &str) -> Result<Entry> {
        if !self.cfg.writable {
            return Err(Error::Unsupported("create_dir"));
        }
        let path = join(parent_id, name);
        self.dav
            .mkcol(&encode_path(&path))
            .await
            .map_err(map_dav_err)?;
        Ok(Entry {
            id: path,
            name: name.to_owned(),
            is_dir: true,
            size: None,
            mtime: None,
            etag: None,
            thumb: None,
            media_tab: None,
        })
    }
}

/// `Allow` 头列出的方法，统一成大写。
fn allowed_methods(resp: &reqwest::Response) -> Option<std::collections::HashSet<String>> {
    let allow = resp.headers().get(ALLOW)?.to_str().ok()?;
    Some(allow.split(',').map(|m| m.trim().to_ascii_uppercase()).collect())
}

/// 响应里的版本标识：优先 ETag，没有就用 Last-Modified，都没有则为 `None`。
fn revision_of(headers: &HeaderMap) -> Option<String> {
    let text = |name| headers.get(name).and_then(|v: &HeaderValue| v.to_str().ok());
    text(ETAG)
        .map(|v| format!("etag:{v}"))
        .or_else(|| text(LAST_MODIFIED).map(|v| format!("mtime:{v}")))
}

/// 保留最后一个字节直到 EOF 已确认，既不全量缓冲，也不让过长流被 HTTP 截成成功。
struct ExactUploadReader {
    inner: Box<dyn AsyncRead + Unpin + Send>,
    remaining: u64,
    last: Option<u8>,
    progress: Arc<UploadProgress>,
}

/// 上传进行到哪一步，用来分辨「网络卡住」与「该等」。
struct UploadProgress(Mutex<(UploadStage, Instant)>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum UploadStage {
    /// 刚交出一块数据，等网络把它发走。
    Sending,
    /// 网络在等我们：源还没有新数据，比如用户暂停了任务，或另一端下载得慢。
    WaitingForSource,
    /// 全部交出去了，等服务端答复。
    Finished,
}

impl UploadProgress {
    fn new(empty: bool) -> Self {
        let stage = if empty { UploadStage::Finished } else { UploadStage::Sending };
        Self(Mutex::new((stage, Instant::now())))
    }

    fn enter(&self, stage: UploadStage) {
        if let Ok(mut g) = self.0.lock() {
            *g = (stage, Instant::now());
        }
    }

    fn finished(&self) -> bool {
        self.0.lock().is_ok_and(|g| g.0 == UploadStage::Finished)
    }

    fn stalled(&self, idle: Duration) -> bool {
        let Ok(g) = self.0.lock() else { return true };
        match g.0 {
            UploadStage::Sending => g.1.elapsed() > idle,
            UploadStage::WaitingForSource => false,
            UploadStage::Finished => g.1.elapsed() > COMMIT_TIMEOUT.max(idle),
        }
    }
}

impl AsyncRead for ExactUploadReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let polled = this.poll_exact(cx, buf);
        if !this.progress.finished() {
            this.progress.enter(if polled.is_pending() {
                UploadStage::WaitingForSource
            } else {
                UploadStage::Sending
            });
        }
        polled
    }
}

impl ExactUploadReader {
    fn poll_exact(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self;
        if buf.remaining() == 0 || this.progress.finished() {
            return Poll::Ready(Ok(()));
        }
        if this.remaining > 1 {
            let limit = (this.remaining - 1).min(buf.remaining() as u64) as usize;
            let mut read_buf = ReadBuf::new(&mut buf.initialize_unfilled()[..limit]);
            match Pin::new(&mut this.inner).poll_read(cx, &mut read_buf) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {}
            }
            let count = read_buf.filled().len();
            if count == 0 {
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "上传源短于声明长度",
                )));
            }
            this.remaining -= count as u64;
            buf.advance(count);
            return Poll::Ready(Ok(()));
        }
        if this.remaining == 1 {
            let mut byte = [0u8; 1];
            let mut read_buf = ReadBuf::new(&mut byte);
            match Pin::new(&mut this.inner).poll_read(cx, &mut read_buf) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {}
            }
            let Some(&last) = read_buf.filled().first() else {
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "上传源短于声明长度",
                )));
            };
            this.last = Some(last);
            this.remaining = 0;
        }
        let mut extra = [0u8; 1];
        let mut read_buf = ReadBuf::new(&mut extra);
        match Pin::new(&mut this.inner).poll_read(cx, &mut read_buf) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => {}
        }
        if !read_buf.filled().is_empty() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "上传源超过声明长度",
            )));
        }
        if let Some(last) = this.last.take() {
            buf.put_slice(&[last]);
        }
        this.progress.enter(UploadStage::Finished);
        Poll::Ready(Ok(()))
    }
}

/// 先验证范围再消费响应体，防止错误偏移污染密文缓存，或把整文件伪装成 206。
fn range_response_len(value: &str, offset: u64, requested_end: u64) -> Result<u64> {
    let invalid = || Error::Protocol("Content-Range 与请求区间不符".into());
    let rest = value.strip_prefix("bytes ").ok_or_else(invalid)?;
    let (range, total) = rest.split_once('/').ok_or_else(invalid)?;
    let (start, end) = range.split_once('-').ok_or_else(invalid)?;
    let number = |s: &str| -> Result<u64> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        s.parse().map_err(|_| invalid())
    };
    let start = number(start)?;
    let end = number(end)?;
    if start != offset || end < start || end > requested_end {
        return Err(invalid());
    }
    if total != "*" {
        let total = number(total)?;
        if end >= total || (end < requested_end && end != total - 1) {
            return Err(invalid());
        }
    }
    end.checked_sub(start)
        .and_then(|n| n.checked_add(1))
        .ok_or_else(invalid)
}

/// 这个地址是不是指向本机（或链路本地）。
///
/// # 为什么要单独判断，而不是信任系统的「代理例外」
///
/// `reqwest` **不会**自动为 `127.0.0.1` 绕过代理。它在 Windows 上读注册表里的
/// `ProxyEnable` / `ProxyServer` / `ProxyOverride`（经由 `hyper-util`），但
/// `ProxyOverride` 用的是 WinINET 的通配语法（`127.*`、`<local>`），而
/// `hyper-util` 的 `NoProxy` 只认精确 IP、CIDR 和域名后缀——`127.*` 和
/// `<local>` 两种写法它都表达不了，于是对 IP 形式的主机就只查 IP 匹配表，
/// 本机地址**一个都不在里面**。
///
/// 结果是：用户开着系统代理（很常见）去访问局域网或本机的 WebDAV 时，请求会被
/// 送进代理，而代理连不到那个内网地址，于是回一个**代理自己生成的**错误。
///
/// 这个现象极具误导性：我们的集成测试服务端只会回 401 和 207，却出现过一次
/// 502 —— 502 是代理回的，不是服务端回的。当时的报错是「错误密码应分类为
/// Unauthorized，实际 502」，看起来像认证分类逻辑坏了，而真正的原因与认证
/// 毫无关系。用户侧的表现会更糟：他会以为自己的 NAS 或 WebDAV 服务出了问题。
///
/// 所以这里显式绕过。判断范围取「本机 + 链路本地」而不是「所有私有网段」：
/// 企业环境里确实存在需要经代理访问内网的配置，把 `10.0.0.0/8` 一起排除会
/// 反过来破坏那种场景；而本机地址经代理转发在任何配置下都没有意义。
fn is_loopback_host(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_link_local(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        // 主机名形式：只认这两个字面量。不做 DNS 解析——构造客户端时
        // 发同步 DNS 请求会阻塞 UI，而且解析结果还可能变。
        Some(url::Host::Domain(d)) => {
            d.eq_ignore_ascii_case("localhost") || d.eq_ignore_ascii_case("localhost.")
        }
        None => false,
    }
}

/// 把 `reqwest_dav` 的错误映射成分类错误。
fn map_dav_err(e: reqwest_dav::Error) -> Error {
    // 错误文本还带 URL/端口，搜“401”会把端口 40123 的断线错报为密码错误。
    // 库已公开真实响应码，应按类型取值，XML 解码失败也不该无限网络重试。
    let status = match &e {
        reqwest_dav::Error::Decode(reqwest_dav::DecodeError::StatusMismatched(e)) => {
            Some(e.response_code)
        }
        reqwest_dav::Error::Decode(reqwest_dav::DecodeError::Server(e)) => Some(e.response_code),
        reqwest_dav::Error::Reqwest(e) => e.status().map(|s| s.as_u16()),
        _ => None,
    };
    if let Some(status) = status.and_then(|s| StatusCode::from_u16(s).ok()) {
        return WebDavStore::map_status(status, "WebDAV");
    }
    match e {
        reqwest_dav::Error::Reqwest(e) => Error::Network(e.to_string()),
        other => Error::Protocol(other.to_string()),
    }
}

/// 归一化路径，用于比较两个 href 是否指向同一处。
fn normalize(p: &str) -> String {
    // Entry.id 与调用方路径都已解码，不能再把文件名字面的 %2F 误当斜杠。
    p.trim_matches('/').to_owned()
}

/// GET 和 DAV 动词共用编码规则，否则 MOVE 的 Destination 会带中文或 URL 分隔符。
fn encode_path(path: &str) -> String {
    path.split('/')
        .map(|seg| percent_encoding::utf8_percent_encode(seg, PATH_SEGMENT).to_string())
        .collect::<Vec<_>>()
        .join("/")
}

fn percent_decode(s: &str) -> String {
    percent_encoding::percent_decode_str(s)
        .decode_utf8_lossy()
        .into_owned()
}

/// 取路径最后一段作为显示名。
fn basename(p: &str) -> String {
    p.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(p)
        .to_owned()
}

/// 取父路径。
fn dirname(p: &str) -> String {
    let t = p.trim_end_matches('/');
    match t.rfind('/') {
        Some(i) => t.get(..i).unwrap_or("").to_owned(),
        None => String::new(),
    }
}

/// 拼接目录与名字，避免出现 `//` 或缺少分隔符。
fn join(dir: &str, name: &str) -> String {
    let d = dir.trim_end_matches('/');
    let n = name.trim_start_matches('/');
    if d.is_empty() {
        format!("/{n}")
    } else {
        format!("{d}/{n}")
    }
}

/// 最小 base64 编码。
///
/// 只为 Basic 认证这一处，不值得为它引入一个依赖。
fn base64_encode(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for c in input.chunks(3) {
        let b0 = *c.first().unwrap_or(&0) as u32;
        let b1 = *c.get(1).unwrap_or(&0) as u32;
        let b2 = *c.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        let idx = [(n >> 18) & 63, (n >> 12) & 63, (n >> 6) & 63, n & 63];
        out.push(T[idx[0] as usize] as char);
        out.push(T[idx[1] as usize] as char);
        out.push(if c.len() > 1 {
            T[idx[2] as usize] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[idx[3] as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 不这样会怎样：错误文本里的 expected_code=401 会覆盖真实的 503。
    /// 不这样会怎样：密码在公共 Wi-Fi 上被人看到，而用户从没被提醒过。
    #[test]
    fn only_plain_http_to_other_machines_counts_as_clear() {
        let clear = |url: &str| {
            WebDavConfig { base_url: url.to_owned(), ..WebDavConfig::default() }.sends_in_clear()
        };
        assert!(clear("http://192.168.1.5:5244/dav/"));
        assert!(clear("HTTP://nas.example.com/dav"));
        for ok in ["https://nas.example.com/dav", "http://127.0.0.1:5244/dav", "http://localhost/", "http://[::1]:80/"] {
            assert!(!clear(ok), "{ok}");
        }
    }

    #[test]
    fn dav_status_uses_response_code_instead_of_matching_text() {
        let error = reqwest_dav::Error::Decode(reqwest_dav::DecodeError::StatusMismatched(
            reqwest_dav::StatusMismatchedError {
                response_code: 503,
                expected_code: 401,
            },
        ));
        assert!(
            matches!(map_dav_err(error), Error::Network(_)),
            "应按真实 503 重试，不能弹登录"
        );
    }

    fn store(writable: bool) -> WebDavStore {
        WebDavStore::new(WebDavConfig {
            base_url: String::from("https://dav.example.com/dav"),
            username: String::from("u"),
            password: String::from("p"),
            writable,
            ..WebDavConfig::default()
        })
        .expect("构造客户端")
    }

    /// 本机地址必须被判成「不走代理」，公网地址必须照常走代理。
    ///
    /// 不这样会怎样：reqwest 不会自动为 127.0.0.1 绕过代理（Windows 的
    /// ProxyOverride 用的是 `127.*`、`<local>` 这类通配语法，hyper-util 的
    /// NoProxy 表达不了，于是对 IP 主机只查 IP 匹配表，本机地址一个都不在
    /// 里面）。于是用户开着系统代理访问本机或局域网 WebDAV 时，请求被送进
    /// 代理，代理连不到那个内网地址，回一个代理自己生成的错误——用户会以为
    /// 自己的 NAS 坏了。我们的集成测试也因此出现过一次 502，而那个服务端
    /// 只会回 401/207。
    ///
    /// 反向的断言同样重要：**不能为了省事把所有地址都绕过代理**，否则墙后
    /// 的用户访问公网 WebDAV 会直接连不上。
    #[test]
    fn loopback_bypasses_proxy_but_public_hosts_do_not() {
        for s in [
            "http://127.0.0.1:8080/dav",
            "http://127.1.2.3/dav",
            "http://[::1]:8080/dav",
            "http://localhost:8080/dav",
            "http://LOCALHOST/dav",
            // 链路本地（169.254/16）：DHCP 失败时的自动地址，同样不该经代理
            "http://169.254.1.2/dav",
        ] {
            let u = url::Url::parse(s).expect("合法地址");
            assert!(is_loopback_host(&u), "{s} 应当绕过代理");
        }

        for s in [
            "https://dav.example.com/dav",
            "https://127.0.0.1.example.com/dav",
            "https://notlocalhost/dav",
            "https://localhost.example.com/dav",
            // 私有网段**不**绕过：企业环境里确实存在经代理访问内网的配置，
            // 把 10/8 一起排除会反过来破坏那种场景
            "http://10.0.0.5/dav",
            "http://192.168.1.10/dav",
        ] {
            let u = url::Url::parse(s).expect("合法地址");
            assert!(!is_loopback_host(&u), "{s} 不该绕过代理");
        }
    }

    /// 列目录与读文件必须共用同一个 HTTP 客户端。
    ///
    /// 不这样会怎样：代理策略只作用在 GET 上，而列目录走的是 reqwest_dav 自己
    /// 建的客户端、仍旧经代理——于是「能打开文件但列不出目录」，或者反过来。
    /// 这正是实际踩到的那个 502：失败的是 PROPFIND，不是 GET。
    ///
    /// 这里只能验证「确实调用了 set_agent」这件事的可观察后果：构造一个指向
    /// 本机的 store 不报错，且它内部两个客户端来自同一次 build。真正的证据是
    /// tests/webdav_server.rs 在故意设置死代理时仍全部通过。
    #[test]
    fn dav_client_shares_the_configured_agent() {
        let s = WebDavStore::new(WebDavConfig {
            base_url: String::from("http://127.0.0.1:8080/dav"),
            username: String::from("u"),
            password: String::from("p"),
            ..WebDavConfig::default()
        })
        .expect("本机地址应当能构造");
        // 配置回填必须保留原地址，否则设置界面会显示成另一个地址
        assert_eq!(s.config().base_url, "http://127.0.0.1:8080/dav");
    }

    /// 只读配置必须拒绝所有写操作，而且是在**发请求之前**。
    ///
    /// 不这样会怎样：向只读账号发 DELETE，服务端可能返回 403，也可能
    /// 意外成功（账号权限与用户选择不一致时）——后者就是数据丢失。
    #[test]
    fn read_only_refuses_writes_before_request() {
        let s = store(false);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("建运行时");
        assert!(matches!(
            rt.block_on(s.delete("/a")),
            Err(Error::Unsupported("delete"))
        ));
        assert!(matches!(
            rt.block_on(s.write("/", "a", b"x")),
            Err(Error::Unsupported("write"))
        ));
        assert!(matches!(
            rt.block_on(s.rename("/a", "b", OnExisting::Refuse)),
            Err(Error::Unsupported("rename"))
        ));
        assert!(matches!(
            rt.block_on(s.create_dir("/", "d")),
            Err(Error::Unsupported("create_dir"))
        ));
        assert!(!s.capabilities().any_write(), "能力位图要与行为一致");
    }

    /// 路径要编码，但 `/` 必须保留为分隔符；扩展名点号不能被编码。
    ///
    /// 不这样会怎样：把 `/` 也编码，整条路径会变成一个文件名，
    /// 服务端返回 404，而错误信息里看不出是编码问题。把 `.` 编码成 `%2E`
    /// 则会在坚果云等把 `%2E` 当字面量的服务端上直接 404（真实服务器回归）。
    #[test]
    fn url_encodes_segments_but_keeps_slash() {
        let s = store(false);
        let u = s.url_for("影视/沙丘 2.mkv");
        assert!(u.starts_with("https://dav.example.com/dav/"));
        assert!(u.contains('/'), "分隔符要保留");
        assert!(!u.contains(' '), "空格必须编码");
        assert!(!u.contains('影'), "中文必须编码");
        assert!(u.contains(".mkv"), "扩展名点号必须保留");
        assert!(!u.contains("%2E"), "点号不能编码成 %2E");
        // 段数不变
        assert_eq!(
            u.trim_start_matches("https://dav.example.com/dav/")
                .split('/')
                .count(),
            2
        );
    }

    /// unreserved 字符（`. - _ ~`）原样保留，只有空格这类才编码。
    ///
    /// 不这样会怎样：备份类文件名 `Movie-2_backup.tar.omy` 被编码成一串
    /// `%2D`/`%5F`/`%2E`，部分服务端无法识别，且日志完全不可读。
    #[test]
    fn url_keeps_unreserved_punctuation() {
        let s = store(false);
        let u = s.url_for("My Movie-2_backup.tar.omy");
        assert!(u.ends_with("My%20Movie-2_backup.tar.omy"), "实际: {u}");
        assert!(!u.contains("%2D") && !u.contains("%5F") && !u.contains("%2E"));
    }

    /// 不这样会怎样：href 的短期签名混进对象身份，刷新后收藏与缓存认不出同一文件。
    #[test]
    fn href_identity_is_relative_and_excludes_transport_query() {
        let s = store(false);
        for (href, id) in [
            ("/dav/%E4%B8%AD%E6%96%87%20%23%25.txt", "/中文 #%.txt"),
            (
                "https://dav.example.com/dav/file?token=old#download",
                "/file",
            ),
            ("https://dav.example.com/dav/file?token=new", "/file"),
            ("/dav/%252F", "/%2F"),
            ("file.txt", "/file.txt"),
            ("/dav/", "/"),
        ] {
            assert_eq!(
                s.id_from_href(href).expect("位置根内 href"),
                id,
                "只解码一次并保留稳定相对身份"
            );
        }
        for href in ["/dav-other/file", "https://other.example.com/dav/file"] {
            assert!(
                s.id_from_href(href).is_err(),
                "不能把其它根或主机的地址猜成当前位置条目"
            );
        }
        assert_eq!(
            encode_path("/中文 #?%.txt"),
            "/%E4%B8%AD%E6%96%87%20%23%3F%25.txt",
            "所有 DAV 动词都要使用相同编码"
        );
    }

    /// 根路径要能正确拼出来。
    #[test]
    fn url_for_root() {
        let s = store(false);
        assert_eq!(s.url_for(""), "https://dav.example.com/dav/");
    }

    /// Basic 认证编码必须正确，否则每次请求都 401。
    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        // 实际用法：user:pass
        assert_eq!(base64_encode(b"u:p"), "dTpw");
    }

    /// Debug 输出不能带出密码。
    ///
    /// 不这样会怎样：错误信息里顺手 `{:?}` 一下，明文密码就进了日志。
    #[test]
    fn debug_does_not_leak_password() {
        let s = store(true);
        let d = format!("{s:?}");
        assert!(
            !d.contains('p') || !d.contains("password"),
            "不能出现密码字段"
        );
        assert!(!d.contains("Basic"));
        assert!(d.contains("dav.example.com"), "该有的定位信息要有");
    }

    /// 路径工具要处理好首尾斜杠。
    #[test]
    fn path_helpers() {
        assert_eq!(join("/a", "b"), "/a/b");
        assert_eq!(join("/a/", "b"), "/a/b");
        assert_eq!(join("", "b"), "/b");
        assert_eq!(dirname("/a/b/c.txt"), "/a/b");
        assert_eq!(dirname("/a"), "");
        assert_eq!(basename("/a/b/c.txt"), "c.txt");
        assert_eq!(basename("/a/b/"), "b");
    }

    /// 归一化要能识别出「同一个目录的不同写法」。
    ///
    /// 不这样会怎样：PROPFIND 返回的自身条目去不掉，每进一层目录
    /// 就多出一个指向自己的项，用户会看到无限嵌套。
    #[test]
    fn normalize_identifies_same_path() {
        assert_eq!(normalize("/a/b/"), normalize("a/b"));
        assert_eq!(normalize("/影视/"), normalize("影视"));
        assert_eq!(
            normalize("/%2F/"),
            "%2F",
            "字面的百分号名字不能被再次解码成根目录"
        );
    }

    /// 可写配置声明的能力要与实际一致。
    #[test]
    fn writable_caps() {
        let c = store(true).capabilities();
        assert!(c.write && c.delete && c.rename && c.create_dir);
        assert!(!c.random_write, "WebDAV 没有部分写");
        assert!(c.range_read);
    }
}
