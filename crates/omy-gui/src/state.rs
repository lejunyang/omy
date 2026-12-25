//! 应用状态：会话密钥、扫描结果、已打开的文件。
//!
//! # 设计要点：解锁状态是数据，不是视图
//!
//! `docs/research/08-ui-ux-design.md` §10 从原型验证中得出一条结论：
//! 锁定态**不能**用「对 DOM 做可逆的样式覆盖」实现。原因是有些文件
//! 本来就因为密码不匹配而处于锁定态，若解锁时统一重设为「正常」，
//! 这些文件会被错误地显示成已解锁——这是信息泄露。
//!
//! 所以这里把每个文件的 `unlocked` 做成**数据字段**（来自 core 的
//! [`UnlockOutcome`]），前端只做无状态渲染。锁定时后端直接把
//! 文件列表清空并抹掉密钥，前端拿到的就是空列表，没有「还原」一说。
//!
//! # 为什么明文不进 State
//!
//! 这里只保存密钥与元信息，**不缓存任何解密后的明文**。
//! 明文只在协议处理器里按需产生、随响应发走、立即丢弃。
//! 用户要求「缓存放内存」（决策 D-21）指的是解密块缓存，
//! 那是 `omy-core` 内部的事，不是 GUI 层持有整个文件。

use omy_core::scan::{ScanHit, UnlockOutcome};
use omy_core::session::SessionKeys;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// 一个已被识别的 `.omy` 文件在 UI 中的表示。
///
/// 字段刻意做成扁平的可序列化结构，而不是直接把 [`ScanHit`] 丢给前端：
/// `ScanHit` 里含 `FixedHeader`，其中有盐、slot 等密码学材料，
/// 没有任何理由送进 WebView。
#[derive(Debug, Clone, serde::Serialize)]
pub struct FileEntry {
    /// 稳定标识，前端用它请求内容。
    pub id: String,
    /// 磁盘路径（用于「在文件管理器中显示」等操作）。
    pub path: String,
    /// 展示用名称：解锁则为真实文件名，否则为占位。
    pub name: String,
    /// **是否已解锁**——渲染的唯一依据。
    pub unlocked: bool,
    /// 明文大小；锁定时为 `None`，前端显示「密码未解锁」。
    ///
    /// 不能在锁定时返回密文大小：文档 §10 指出文件大小配合数量
    /// 仍可推断库内容规模，属于信息泄露。
    pub size: Option<u64>,
    /// 磁盘上的密文大小，任何时候都可见（它本来就藏不住）。
    pub encrypted_size: u64,
    /// 媒体类别，决定用哪个预览器。锁定时为 `None`。
    pub kind: Option<String>,
    /// MIME，供 `<video>` / `<img>` 使用。锁定时为 `None`。
    pub mime: Option<String>,
    /// 播放分级 `p1` / `p2` / `p3`，对应 UI 的 ⚡🔄🐌。
    pub tier: Option<String>,
    /// 分级理由，如「容器与编码均被 WebView 原生支持」。
    ///
    /// 界面把它做成角标的悬停提示：单看一个 🐌 用户无从理解，
    /// 有人直接问过「蜗牛是什么意思」。
    pub tier_reason: Option<String>,
    /// 时长（毫秒），音视频才有。
    pub duration_ms: Option<u64>,
    /// 画面尺寸。
    pub width: Option<u32>,
    /// 画面尺寸。
    pub height: Option<u32>,
    /// 是否带加密缩略图。
    pub has_thumbnail: bool,
    /// 该图片格式 WebView 认不认；`true` 表示需要先转码再显示。
    ///
    /// 前端据此决定请求原图还是转码版本。不能让前端自己按后缀猜——
    /// 判定规则会随浏览器支持情况变化，散在两处早晚会不一致。
    pub needs_transcode: bool,
    /// 命中的凭据名称，用于状态栏显示「N 个密码已解锁」。
    pub credential: Option<String>,
    /// 是否是目录容器（一整个文件夹被打包进单个 .omy）。
    ///
    /// 前端据此把它显示成文件夹图标、双击进入而不是尝试预览——
    /// 容器的载荷是多个文件拼接，当成单个文件预览只会得到一堆乱码。
    /// 锁定时恒为 `false`：这个事实本身也属于内容信息。
    pub is_container: bool,
}

impl FileEntry {
    /// 由 core 的扫描命中构造 UI 条目。
    ///
    /// 媒体元信息要等真正打开文件才拿得到（在 TLV 里），
    /// 扫描阶段只填基础字段，媒体字段留空由 `enrich` 补。
    pub fn from_hit(id: String, hit: &ScanHit) -> Self {
        let (unlocked, name, size, credential) = match &hit.unlock {
            UnlockOutcome::Unlocked {
                filename,
                plaintext_size,
                credential,
                ..
            } => {
                // 文件名可能没加密（用户选了保留原名），
                // 也可能加密了但 TLV 读不出——两种都退回磁盘文件名。
                let display = filename.clone().unwrap_or_else(|| {
                    Path::new(&hit.path)
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| String::from("?"))
                });
                (
                    true,
                    display,
                    Some(*plaintext_size),
                    Some(credential.clone()),
                )
            }
            // 打不开：绝不透露任何内容信息。
            // 名称用固定占位而非磁盘文件名——磁盘文件名本身
            // 可能就是「机密报告.omy」这种泄露信息的名字。
            UnlockOutcome::Locked => (false, String::new(), None, None),
        };

        Self {
            id,
            path: hit.path.to_string_lossy().into_owned(),
            name,
            unlocked,
            size,
            encrypted_size: hit.file_size,
            kind: None,
            mime: None,
            tier: None,
            tier_reason: None,
            duration_ms: None,
            width: None,
            height: None,
            has_thumbnail: false,
            needs_transcode: false,
            credential,
            // 容器标志就在文件头的 flags 里，扫描时已经解析过头部，
            // 读它不需要再打开文件。
            //
            // 不能等 `enrich_file` 再填：那个只在预览时才调用，而
            // 「这是不是个文件夹」在**列表刚出来时**就要知道——
            // 否则用户双击会走进单文件预览，看到一堆拼接的字节。
            //
            // 锁定的文件恒为 false：`unlocked` 为假时前端不显示任何
            // 内容信息，「这是个文件夹」也属于内容信息
            is_container: unlocked
                && hit.header.has_flag(omy_core::header::flags::CONTAINER),
        }
    }
}

/// 目录边车打不开时给界面的错误码。
///
/// 旧格式要单独说：密码是对的，报「未解锁」会让人反复去试密码。
#[must_use]
pub fn directory_error_code(e: &omy_core::Error) -> &'static str {
    if matches!(e, omy_core::Error::OutdatedFolder) { "folder_outdated" } else { "locked" }
}

/// 加密文件夹里任意一个文件的头部。不带公钥的目录边车没记盐和算法，要靠它来补。
pub fn sample_header(dir: &std::path::Path) -> Option<omy_core::header::FixedHeader> {
    let sample = omy_core::tree::find_any_file(dir)?;
    let head = omy_core::scan::read_header_area(&sample).ok()?;
    omy_core::file::peek_header(&head).ok()
}

/// 用给定的密钥打开目录边车，见 [`AppState::open_directory`]。
pub fn open_directory_with(keys: &SessionKeys, blob: &[u8], fallback: Option<&omy_core::header::FixedHeader>) -> omy_core::Result<(omy_core::dirsidecar::DirKey, omy_core::crypto::CipherId)> {
    // 放在找样本之前：空的旧文件夹没有样本，会先被说成密码不对
    omy_core::dirsidecar::check_version(blob)?;
    let (salt, cipher) = if blob.get(8) == Some(&omy_core::dirsidecar::SIDECAR_VERSION_PUBLIC) {
        let params = omy_core::dirsidecar::public_sidecar_params(blob)?;
        (params.vault_salt, params.cipher)
    } else {
        let header = fallback.ok_or(omy_core::Error::NoMatchingSlot)?;
        (header.vault_salt, header.cipher_id)
    };
    let keks: Vec<omy_core::crypto::Kek> = keys.all_for(&salt).into_iter().map(|c| c.kek).collect();
    let private: Vec<omy_core::asymmetric::PrivateKey> = keys.private_keys().into_iter().map(|(_, k)| k).collect();
    let (dk, _) = omy_core::dirsidecar::open_sidecar_with_keys(blob, &keks, &private, &salt, cipher)?;
    Ok((dk, cipher))
}

/// 某个锁定周期的凭条：任务开始时领一张，结束时凭它写回会话。
///
/// 加密、改密码、扫描这些任务可能跑很久，期间会话可能被锁定。没有这道核对的话，
/// 任务一结束就把密码装回会话、把真实文件名填回列表，等于应用自己解了锁——
/// 而自动锁定防的正是「人已经走开了」。
pub struct SessionTicket {
    state: std::sync::Arc<AppState>,
    epoch: u64,
}

impl SessionTicket {
    /// 领取之后有没有锁定过。锁定后又重新解锁也算过期：那是新的一轮，
    /// 上一轮的任务无权往里装东西。
    pub fn is_current(&self) -> bool {
        self.state.epoch() == self.epoch
    }

    /// 期间没有锁定过才在会话上执行操作，否则返回 `None`。
    ///
    /// 核对与写入在同一把锁里完成，先核对再另外拿锁会留下一个空档。
    pub fn with_session<T>(&self, f: impl FnOnce(&mut SessionKeys) -> T) -> Option<T> {
        let mut g = self.state.inner.lock().ok()?;
        (g.epoch == self.epoch).then(|| f(&mut g.session))
    }

    /// 期间没有锁定过才替换文件列表，返回是否替换了。
    pub fn set_files(&self, entries: Vec<FileEntry>) -> bool {
        let Ok(mut g) = self.state.inner.lock() else { return false };
        if g.epoch != self.epoch {
            return false;
        }
        g.set_files(entries);
        true
    }
}

/// 全局应用状态。
pub struct AppState {
    inner: Mutex<Inner>,
    /// 未加密文件的访问登记表。
    ///
    /// 单独放在 `Mutex` 之外是有意的：协议层每次请求都要查它，
    /// 而那条路径上不需要碰会话密钥。共用一把锁会让预览请求
    /// 和 Argon2 派生互相等待——大目录里滚动缩略图时很明显。
    pub plain: crate::plain::PlainRegistry,
    /// 容器内文件的访问登记表。
    ///
    /// 与 `plain` 同理放在锁外：协议层每次请求容器内文件都要查它。
    /// 表里只有「所属容器 id + 载荷区间」，没有密钥也没有路径——
    /// 授权判断由协议层拿 id 回查会话完成，见 [`crate::citem`]。
    pub citem: crate::citem::ContainerRegistry,
    /// 视频转换留在用户目录里的明文中间文件，见 [`crate::video::ConvertedFiles`]。
    pub converted: crate::video::ConvertedFiles,
    /// 见过的库，见 [`crate::vault_reg::VaultRegistry`]。
    pub vaults: std::sync::Arc<crate::vault_reg::VaultRegistry>,
}

/// 受锁保护的内部状态。
struct Inner {
    /// 已解锁的凭据。锁定时整体清空。
    session: SessionKeys,
    /// 锁定过多少次，见 [`SessionTicket`]。
    epoch: u64,
    /// 当前列出的文件，按 id 索引。
    files: HashMap<String, FileEntry>,
    /// 显示顺序（`HashMap` 无序，前端要稳定顺序）。
    order: Vec<String>,
    /// 已加入浏览的目录。
    roots: Vec<PathBuf>,
    /// 界面语言，`zh-CN` 或 `en`。
    lang: String,
}

impl Inner {
    fn set_files(&mut self, entries: Vec<FileEntry>) {
        self.order = entries.iter().map(|e| e.id.clone()).collect();
        self.files = entries.into_iter().map(|e| (e.id.clone(), e)).collect();
    }
}

impl AppState {
    /// 创建空状态（锁定态）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                session: SessionKeys::new(),
                epoch: 0,
                files: HashMap::new(),
                order: Vec::new(),
                roots: Vec::new(),
                lang: detect_language(),
            }),
            plain: crate::plain::PlainRegistry::new(),
            citem: crate::citem::ContainerRegistry::new(),
            converted: crate::video::ConvertedFiles::default(),
            // 单测里解锁文件不能往真实数据目录写
            vaults: std::sync::Arc::new(if cfg!(test) {
                crate::vault_reg::VaultRegistry::new_in_memory()
            } else {
                crate::vault_reg::VaultRegistry::new()
            }),
        }
    }

    /// 在会话上执行操作。
    ///
    /// 用闭包而非返回 `MutexGuard`，避免调用方持锁期间做耗时操作
    /// （比如 Argon2 派生或磁盘扫描）把 UI 卡住。
    ///
    /// 锁中毒时返回 `None`：某个线程 panic 过，状态可能已不一致，
    /// 此时继续用这份数据不如让调用方明确处理。
    pub fn with_session<T>(&self, f: impl FnOnce(&mut SessionKeys) -> T) -> Option<T> {
        self.inner.lock().ok().map(|mut g| f(&mut g.session))
    }

    /// 当前会话的一份副本。锁中毒时为空会话，效果等同未解锁。
    ///
    /// 解密、扫描、Argon2 都可能很慢，拿副本在锁外做，既不会卡住别的预览请求，
    /// 也不会让用户按下「锁定」之后还要等它做完。
    pub fn snapshot(&self) -> SessionKeys {
        self.with_session(|s| s.duplicate()).unwrap_or_default()
    }

    /// 领一张当前锁定周期的凭条，见 [`SessionTicket`]。
    pub fn ticket(self: &std::sync::Arc<Self>) -> SessionTicket {
        SessionTicket { state: std::sync::Arc::clone(self), epoch: self.epoch() }
    }

    fn epoch(&self) -> u64 {
        self.inner.lock().map(|g| g.epoch).unwrap_or_default()
    }

    /// 用当前会话打开完整头部。私钥与密码都由会话统一处理，
    /// 预览、还原、远程与缩略图共用入口，不能各自忘记某一种凭据。
    pub fn open_file(&self, data: &[u8]) -> omy_core::Result<omy_core::file::OpenedFile> {
        self.open_file_with(&self.snapshot(), data)
    }

    /// 同 [`Self::open_file`]，但用任务开始时取好的 `keys`，中途锁定不影响它。
    pub fn open_file_with(&self, keys: &SessionKeys, data: &[u8]) -> omy_core::Result<omy_core::file::OpenedFile> {
        let opened = keys.open_file(data)?;
        // 只有密码真的打开过，这个库的参数才可信；用私钥打开说明不了密码的事
        if opened.kek_index.is_some() {
            self.vaults.register_verified(&[crate::vault_reg::VaultMaterial::of(&opened.header)]);
        }
        Ok(opened)
    }

    /// 读取目录名使用的随机 DK；v2 自描述边车让空目录也可用私钥打开。
    pub fn open_directory(&self, blob: &[u8], fallback: Option<&omy_core::header::FixedHeader>) -> omy_core::Result<(omy_core::dirsidecar::DirKey, omy_core::crypto::CipherId)> {
        open_directory_with(&self.snapshot(), blob, fallback)
    }

    /// 是否有任何已解锁的凭据。
    pub fn is_unlocked(&self) -> bool {
        self.inner
            .lock()
            .map(|g| !g.session.is_empty())
            .unwrap_or(false)
    }

    /// 已解锁的凭据数量，状态栏显示用。
    pub fn credential_count(&self) -> usize {
        self.inner.lock().map(|g| g.session.len()).unwrap_or(0)
    }

    /// 替换文件列表。只给测试用：扫描要跑一阵子，正式代码一律走
    /// [`SessionTicket::set_files`]，避免锁定之后又把真名填回来。
    #[cfg(test)]
    pub fn set_files(&self, entries: Vec<FileEntry>) {
        if let Ok(mut g) = self.inner.lock() {
            g.set_files(entries);
        }
    }

    /// 按显示顺序取出所有条目。
    pub fn files(&self) -> Vec<FileEntry> {
        self.inner
            .lock()
            .map(|g| {
                g.order
                    .iter()
                    .filter_map(|id| g.files.get(id).cloned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 按 id 取单个条目。
    pub fn file(&self, id: &str) -> Option<FileEntry> {
        self.inner.lock().ok().and_then(|g| g.files.get(id).cloned())
    }

    /// 就地更新某个条目（用于补充媒体元信息）。
    pub fn update_file(&self, id: &str, f: impl FnOnce(&mut FileEntry)) {
        if let Ok(mut g) = self.inner.lock()
            && let Some(e) = g.files.get_mut(id) {
                f(e);
            }
    }

    /// 记录一个浏览目录。
    pub fn add_root(&self, p: PathBuf) {
        if let Ok(mut g) = self.inner.lock()
            && !g.roots.contains(&p) {
                g.roots.push(p);
            }
    }

    /// 当前所有浏览目录。
    pub fn roots(&self) -> Vec<PathBuf> {
        self.inner.lock().map(|g| g.roots.clone()).unwrap_or_default()
    }

    /// 锁定：抹掉密钥并清空文件列表。
    ///
    /// 必须**同时**清空文件列表。只抹密钥的话，前端还留着上一次的
    /// 文件名和缩略图，锁定就成了假象。
    pub fn lock(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.session.lock();
            g.epoch = g.epoch.wrapping_add(1);
            g.files.clear();
            g.order.clear();
        }
        // 明文 token 也一并作废。这些文件本来就以明文躺在磁盘上，
        // 清不清都拦不住直接去磁盘打开的人；但留着一批可用 token
        // 与「锁定后什么都看不到」的预期不符
        self.plain.clear();
        // 容器内文件的 token 同样作废。这一条比明文那条更要紧：
        // 上面的 files.clear() 已经让协议层回查 entry id 时查不到，
        // 但两道防线里任何一道单独成立都不该被当成可以省掉另一道
        self.citem.clear();
        // 转换产物是完整的明文视频。锁定会清空选择，加密对话框已经无事可做，
        // 留着它们只会变成没人清理的残留
        self.converted.discard_all();
    }

    /// 当前界面语言。
    pub fn lang(&self) -> String {
        self.inner
            .lock()
            .map(|g| g.lang.clone())
            .unwrap_or_else(|_| String::from("en"))
    }

    /// 设置界面语言。
    pub fn set_lang(&self, lang: String) {
        if let Ok(mut g) = self.inner.lock() {
            g.lang = lang;
        }
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

/// 探测系统语言，返回 `zh-CN` 或 `en`。
///
/// 按文档 §7.1 的顺序：系统 locale → 英语兜底。
/// （用户手动设置在前端持久化，启动时会覆盖这里的结果。）
///
/// 首期只有简中和英文（决策 D-29），所以任何中文变体
/// —— `zh-TW` / `zh-HK` / `zh-Hans` —— 都归到 `zh-CN`。
/// 这比回退到英文更合理：繁体用户读简体远比读英文容易。
#[must_use]
pub fn detect_language() -> String {
    let raw = sys_locale::get_locale().unwrap_or_else(|| String::from("en"));
    normalize_language(&raw)
}

/// 把系统 locale 归一化到支持的语言标签。
#[must_use]
pub fn normalize_language(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("zh") {
        String::from("zh-CN")
    } else {
        String::from("en")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_normalization() {
        // 所有中文变体都归到简中——首期只有简中和英文，
        // 让繁体用户读简体好过让他们读英文
        for z in ["zh", "zh-CN", "zh-TW", "zh-HK", "zh-Hans", "ZH_CN", "zh_SG"] {
            assert_eq!(normalize_language(z), "zh-CN", "{z} 应归为简中");
        }
        // 其余一律英文
        for e in ["en", "en-US", "ja-JP", "de", "fr-FR", "", "xx"] {
            assert_eq!(normalize_language(e), "en", "{e} 应归为英文");
        }
    }

    #[test]
    fn new_state_is_locked() {
        let s = AppState::new();
        assert!(!s.is_unlocked(), "新建状态必须是锁定的");
        assert_eq!(s.credential_count(), 0);
        assert!(s.files().is_empty());
    }

    #[test]
    fn lock_clears_files_not_just_keys() {
        // 这条断言守护一个真实的信息泄露：
        // 若锁定只抹密钥而不清文件列表，前端会继续显示
        // 上一次的真实文件名——锁定就成了假象
        let s = AppState::new();
        s.set_files(vec![FileEntry {
            id: String::from("a"),
            path: String::from("/x/a.omy"),
            name: String::from("机密报告.docx"),
            unlocked: true,
            size: Some(1024),
            encrypted_size: 2048,
            kind: Some(String::from("document")),
            mime: None,
            tier: None,
            tier_reason: None,
            duration_ms: None,
            width: None,
            height: None,
            has_thumbnail: false,
            needs_transcode: false,
            credential: Some(String::from("main")),
            // 设成 true 顺带验证容器标记也随锁定一起消失
            is_container: true,
        }]);
        assert_eq!(s.files().len(), 1);

        s.lock();

        assert!(s.files().is_empty(), "锁定后文件列表必须清空");
        assert!(s.file("a").is_none(), "锁定后不能再按 id 取到条目");
        assert!(!s.is_unlocked());
    }

    #[test]
    fn work_started_before_a_lock_cannot_unlock_the_app_again() {
        let s = std::sync::Arc::new(AppState::new());
        let salt: [u8; 16] = core::array::from_fn(|i| (i as u8).wrapping_mul(7) ^ 0x3D);
        let weak = omy_core::crypto::Argon2Params::TEST_WEAK;
        let ticket = s.ticket();
        assert_eq!(ticket.with_session(|k| k.add_password("main", &salt, "a", weak).is_ok()), Some(true));
        // 批量任务开始时取好的密钥
        let keys = s.snapshot();

        s.lock();

        // 不这样会怎样：加密大文件期间自动锁定，任务一结束应用又自己解锁了
        assert!(ticket.with_session(|k| k.add_password("main", &salt, "a", weak).is_ok()).is_none());
        assert!(!s.is_unlocked());
        // 锁定后又由用户重新解锁，上一轮的任务同样无权写回
        s.with_session(|k| k.add_password("main", &salt, "b", weak).expect("kdf"));
        assert!(!ticket.is_current());
        assert!(!ticket.set_files(Vec::new()));
        // 已经开始的批量还原要能做完：副本不随锁定清空，
        // 否则第一个文件之后全部报「未解锁」
        assert_eq!(keys.all_for(&salt).len(), 1);
    }

    /// 锁定必须让容器内文件的 token 一起失效。
    ///
    /// 这些 token 指向的是**解密后**的载荷区间，锁定的语义就是
    /// 「这些都不该再读得到」。协议层还会拿 entry id 回查一次解锁状态，
    /// 但两道防线里任何一道都不该因为另一道存在而省掉。
    #[test]
    fn lock_clears_container_tokens() {
        let s = AppState::new();
        let t = s
            .citem
            .register(crate::citem::ContainerRef {
                entry_id: String::from("a"),
                inner_path: String::from("secret/plan.txt"),
                offset: 0,
                size: 10,
                mime: String::from("text/plain"),
            })
            .unwrap_or_default();
        assert!(s.citem.resolve(&t).is_some());

        s.lock();

        assert!(
            s.citem.resolve(&t).is_none(),
            "锁定后容器内文件的 token 必须失效"
        );
    }

    #[test]
    fn file_order_is_stable() {
        // HashMap 无序，必须靠 order 维持前端看到的顺序
        let s = AppState::new();
        let mk = |id: &str| FileEntry {
            id: id.to_owned(),
            path: format!("/x/{id}"),
            name: id.to_owned(),
            unlocked: true,
            size: Some(1),
            encrypted_size: 1,
            kind: None,
            mime: None,
            tier: None,
            tier_reason: None,
            duration_ms: None,
            width: None,
            height: None,
            has_thumbnail: false,
            needs_transcode: false,
            credential: None,
            is_container: false,
        };
        s.set_files(vec![mk("z"), mk("a"), mk("m")]);
        let names: Vec<String> = s.files().into_iter().map(|e| e.id).collect();
        assert_eq!(names, vec!["z", "a", "m"], "顺序必须与插入一致");
    }
}
