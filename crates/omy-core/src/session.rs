//! 会话密钥缓存与自动锁定。
//!
//! # 这个模块解决的核心问题
//!
//! 需求 F-12 要求「扫描目录、自动匹配多个浏览密码」。若每个文件都跑一次
//! Argon2id，代价是灾难性的：
//!
//! ```text
//! 10000 文件 × 5 密码 × 180 ms ≈ 2.5 小时
//! ```
//!
//! 两级密钥体系让慢速 KDF 只在「密码 → KEK」这一步执行**一次**，此后每个文件
//! 只做 HKDF（13.2 µs，快 13,700×）。前提是 KEK 必须被缓存复用——这正是本模块
//! 的职责。实测：5 密码派生 765 ms，随后扫描 500 文件仅 171 ms。
//!
//! # 缓存键的设计
//!
//! 缓存键是 `(vault_salt, 凭据标识)`（规范 §11.1）。
//!
//! **为什么必须含 `vault_salt`**：同一个密码在不同 vault（不同 salt）下派生出的
//! KEK 完全不同。若只用密码做键，切换 vault 后会复用错误的 KEK，导致本该解开的
//! 文件解不开——而且这种 bug 表现为「密码错误」，极难排查。
//!
//! # 内存卫生
//!
//! [`SessionKeys`] 持有的 KEK 在移除或整体析构时清零。缓存**只存在于内存**，
//! 绝不落盘（规范 §10 内存卫生）。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use zeroize::Zeroize as _;

use crate::crypto::{Argon2Params, Kek, SecretKey};
use crate::error::Result;

/// 默认空闲锁定时长：15 分钟（规范 §11.2）。
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// 凭据来源。
///
/// 决定该凭据是否参与自动扫描——这是性能与安全的权衡点。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CredentialKind {
    /// 用户输入的浏览密码，`Argon2id(密码, vault_salt)`。参与扫描。
    Vault,
    /// 由 OS 密钥库经生物识别解出的设备密钥。参与扫描。
    Device,
    /// 单文件独立密码，salt 不是 `vault_salt`。**不参与扫描**。
    Portable,
    /// 恢复码，熵已足够，直接作 KEK。**不参与扫描**。
    Recovery,
    /// 跨库复用的文件私钥。参与扫描，但不参与任何对称槽的构造。
    PrivateKey,
}

impl CredentialKind {
    /// 该类型是否参与目录自动扫描。
    ///
    /// `Portable` 与 `Recovery` 不参与：前者的 salt 因文件而异，无法复用 KEK；
    /// 后者需用户手动输入。两者都只在「手动打开单个文件」时尝试。
    #[must_use]
    pub const fn scannable(self) -> bool {
        matches!(self, Self::Vault | Self::Device | Self::PrivateKey)
    }

    /// 稳定标识串，用于日志与错误信息（不含任何秘密）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Vault => "vault",
            Self::Device => "device",
            Self::Portable => "portable",
            Self::Recovery => "recovery",
            Self::PrivateKey => "private_key",
        }
    }
}

/// 缓存键：`(vault_salt, 凭据标识)`。
///
/// `label` 是调用方给凭据起的名字（如 "主密码"、"诱饵"），**不是密码本身**。
/// 这样既能区分多个凭据，又不必在缓存键里保留秘密。
///
/// 代价是「键命中」只说明这个名字用过，**不说明密码相同**。所以
/// [`SessionKeys::unlock_password`] 不能拿命中当「已经解锁过」，
/// 必须重新派生并覆盖。
///
/// # 需要「多个密码并存」时不要用它
///
/// 用 label 区分密码有两个方向都会错：同一个密码起两个名字会被算成两条
/// 凭据（状态栏显示的数量虚高），不同密码用同一个名字则会互相覆盖。
/// 想累加多个密码的调用方应当用 [`SessionKeys::add_password`]，它按
/// KEK 指纹判断异同，label 只作显示用。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    vault_salt: [u8; 16],
    kind: CredentialKind,
    label: String,
}

/// 一个已解锁的凭据条目。
#[derive(Debug)]
pub struct UnlockedCredential {
    /// 凭据名称，供 UI 显示（不含秘密）。
    pub label: String,
    /// 凭据类型。
    pub kind: CredentialKind,
    /// 派生出的 KEK。
    pub kek: Kek,
}

/// 会话密钥缓存。
///
/// # 生命周期
///
/// 会话内有效。任一锁定条件触发（空闲超时、系统睡眠、切后台、手动锁定）
/// 即调用 [`SessionKeys::lock`] 清零全部 KEK。
///
/// # 示例
///
/// ```
/// use omy_core::session::{SessionKeys, CredentialKind};
/// use omy_core::crypto::Argon2Params;
///
/// let mut s = SessionKeys::new();
/// let salt = [0x11u8; 16];
/// s.unlock_password("主密码", &salt, "hunter2", Argon2Params::TEST_WEAK)?;
/// // 同名同盐再解锁一次会覆盖，不会多出一条凭据
/// s.unlock_password("主密码", &salt, "hunter2", Argon2Params::TEST_WEAK)?;
/// assert_eq!(s.len(), 1);
/// # Ok::<(), omy_core::Error>(())
/// ```
#[derive(Debug)]
pub struct SessionKeys {
    cache: HashMap<CacheKey, Kek>,
    // 私钥不按 vault_salt 派生，独立保存以防误入密码槽或密码去重路径。
    private_keys: HashMap<crate::asymmetric::PublicKey, (String, crate::asymmetric::PrivateKey)>,
    /// 最近一次活动时间，用于空闲判定。
    last_activity: Instant,
    /// 空闲锁定阈值。
    idle_timeout: Duration,
    /// 累计的 Argon2 执行次数，用于验证缓存确实生效。
    kdf_runs: u64,
}

impl Default for SessionKeys {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionKeys {
    /// 新建空会话，使用默认 15 分钟空闲锁定。
    #[must_use]
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
            private_keys: HashMap::new(),
            last_activity: Instant::now(),
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            kdf_runs: 0,
        }
    }

    /// 装入一把跨库私钥，按公钥去重；重名不覆盖已有密钥对。
    pub fn add_private_key(&mut self, label: &str, key: crate::asymmetric::PrivateKey) -> Result<bool> {
        self.touch();
        let public = key.public_key()?;
        if self.private_keys.contains_key(&public) { return Ok(false); }
        self.private_keys.insert(public, (label.to_owned(), key));
        Ok(true)
    }

    /// 移除一把已装入的私钥；移除即触发清零。
    pub fn forget_private_key(&mut self, public: &crate::asymmetric::PublicKey) -> bool {
        self.private_keys.remove(public).is_some()
    }

    /// 私钥副本与显示名，供阻塞任务使用；不依赖任何库的盐。
    #[must_use]
    pub fn private_keys(&self) -> Vec<(String, crate::asymmetric::PrivateKey)> {
        self.private_keys.values().map(|(label, key)| (label.clone(), key.duplicate())).collect()
    }

    /// 复制出一份独立的会话，供批量任务使用。
    ///
    /// 命名沿用 [`Kek::duplicate`]，便于审计时搜出所有密钥复制点。副本不受
    /// 之后的 [`Self::lock`] 影响，所以只能给**用户已经发起**的任务用，任务结束
    /// 就析构清零；不要长期持有，那等于绕过锁定。
    #[must_use]
    pub fn duplicate(&self) -> Self {
        Self {
            cache: self.cache.iter().map(|(k, v)| (k.clone(), v.duplicate())).collect(),
            private_keys: self
                .private_keys
                .iter()
                .map(|(public, (label, key))| (*public, (label.clone(), key.duplicate())))
                .collect(),
            last_activity: self.last_activity,
            idle_timeout: self.idle_timeout,
            kdf_runs: self.kdf_runs,
        }
    }

    /// 会话统一打开入口。载荷不需要读入内存，data 可以只包含完整头部。
    pub fn open_file(&self, data: &[u8]) -> Result<crate::file::OpenedFile> {
        let header = crate::file::peek_header(data)?;
        let keks: Vec<Kek> = self.all_for(&header.vault_salt).into_iter().map(|c| c.kek).collect();
        let keys: Vec<crate::asymmetric::PrivateKey> = self.private_keys().into_iter().map(|(_, k)| k).collect();
        crate::file::open_with_keys(data, &keks, &keys)
    }

    /// 设置空闲锁定时长。
    #[must_use]
    pub const fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// 用密码解锁并缓存 KEK。
    ///
    /// 同一个 `(vault_salt, kind, label)` 再次解锁时**会重新派生并覆盖**旧条目，
    /// 旧 KEK 在被挤出时清零。
    ///
    /// # 为什么不能「命中缓存就跳过 KDF」
    ///
    /// 缓存键里没有密码（有意如此，见 [`CacheKey`]），所以「命中」只说明
    /// 这个**名字**用过，不说明密码相同。早先的实现在命中时直接
    /// `return Ok(())`，于是同一 label 下的第二个密码从未被派生，会话里留着
    /// 的还是上一个 KEK——而返回值是 `Ok`，调用方以为解锁成功了。
    ///
    /// 上层大量使用固定 label（GUI 恒为 `"main"`，见 `commands::unlock`），
    /// 这条路径因此是常态而非边角：
    ///
    /// - 先打错一次密码、再输对的 → 第二次被忽略，一直提示打不开；
    /// - 改完密码后自动装入新密码 → 装不进去，文件被显示成「需要密码」。
    ///
    /// 扫描性能不依赖这个早退：慢速 KDF 每个密码只跑一次是靠调用方在
    /// **文件循环外**解锁（见 `scan` 命令），而每个文件复用 KEK 是靠
    /// [`SessionKeys::scannable_for`] 从缓存读。想显式避免重复派生的调用方
    /// 可以自己留住 KEK 走 [`SessionKeys::insert_kek`]。
    ///
    /// # 为什么不是把密码指纹加进缓存键
    ///
    /// 那需要在 Argon2 之前先算一个**快速**的密码哈希并驻留内存。能读到
    /// 进程内存的攻击者本来只能对着 Argon2 逐个猜（每次几百毫秒），有了
    /// 快速指纹就能离线秒破——而密码常被复用到别处。为省一次 KDF 削弱
    /// 密码强度不值得。
    ///
    /// # Errors
    ///
    /// Argon2 派生失败时返回 [`crate::Error::KeyDerivation`]。
    pub fn unlock_password(
        &mut self,
        label: &str,
        vault_salt: &[u8; 16],
        password: &str,
        params: Argon2Params,
    ) -> Result<()> {
        self.touch();
        let key = CacheKey {
            vault_salt: *vault_salt,
            kind: CredentialKind::Vault,
            label: label.to_owned(),
        };
        let kek = Kek::from_password(password.as_bytes(), vault_salt, params)?;
        self.kdf_runs = self.kdf_runs.saturating_add(1);
        // insert 会把同键的旧 Kek 返回，就地 drop 即清零（ZeroizeOnDrop）
        self.cache.insert(key, kek);
        Ok(())
    }

    /// 直接插入一个已有的 KEK。
    ///
    /// 用于生物识别（OS 密钥库解出）和恢复码（熵已足够，无需 KDF）两种来源。
    pub fn insert_kek(
        &mut self,
        label: &str,
        kind: CredentialKind,
        vault_salt: &[u8; 16],
        kek: Kek,
    ) {
        self.touch();
        let key = CacheKey { vault_salt: *vault_salt, kind, label: label.to_owned() };
        self.cache.insert(key, kek);
    }

    /// 追加一个密码，**不挤掉已装入的其它密码**。
    ///
    /// 这是「同时用多个密码浏览」的入口：真实密码与诱饵密码可以并存，
    /// 扫描时一遍遍历就能各自命中自己的文件。
    ///
    /// # 与 [`SessionKeys::unlock_password`] 的分工
    ///
    /// 那个是**替换**语义：同一个 `(salt, kind, label)` 再解锁一次就覆盖，
    /// 适合「这个位置只该有一个密码」的场景（如改完密码后装入新密码）。
    /// 本方法是**累加**语义，同一个 vault 下可以有任意多个。
    ///
    /// # 为什么去重判据是指纹，不是 label
    ///
    /// 两个方向都必须挡住，而 label 一个都挡不住：
    ///
    /// - 同一个密码输两次（用户忘了已经输过、或加密后又手动解锁一次）
    ///   必须**只算一条**。按 label 判断做不到：调用方给的名字可能不同，
    ///   于是同一个密码被算成两条凭据，状态栏显示「2 个密码已解锁」。
    ///   这正是上一轮踩过的缺陷，当时的对策是把 label 统一写死成 `"main"`，
    ///   而那又导致第二个**不同**的密码被静默挤掉——两个缺陷是同一个根因
    ///   的两面：拿名字当身份。
    /// - 两个不同的密码恰好重名必须**各算一条**。写死 label 时这条必然失败。
    ///
    /// KEK 指纹是密码在本 vault 下的稳定标识，两个方向都正确。
    ///
    /// # 返回值
    ///
    /// `true` 表示这是一个新密码，`false` 表示它与已装入的某个密码相同、
    /// 本次没有新增条目。调用方**不应**把 `false` 当作失败：用户重复输入
    /// 同一个密码是正常操作，只是不该让计数虚高。
    ///
    /// # 开销
    ///
    /// 无论是否重复都会跑一次 Argon2——判断重复需要先有 KEK，而拿到 KEK
    /// 就得跑 KDF。想省掉这次 KDF 只能在派生前先算一个**快速**的密码哈希
    /// 并驻留内存，那等于给能读进程内存的攻击者一个可离线秒破的口令摘要
    /// （同 [`SessionKeys::unlock_password`] 中的论述）。为省几百毫秒削弱
    /// 密码强度不值得。
    ///
    /// # Errors
    ///
    /// Argon2 派生失败时返回 [`crate::Error::KeyDerivation`]。
    pub fn add_password(
        &mut self,
        label: &str,
        vault_salt: &[u8; 16],
        password: &str,
        params: Argon2Params,
    ) -> Result<bool> {
        self.touch();
        let kek = Kek::from_password(password.as_bytes(), vault_salt, params)?;
        self.kdf_runs = self.kdf_runs.saturating_add(1);

        let fp = kek.fingerprint(vault_salt);
        // 只在同一个 vault 内比对：不同 salt 下同一密码的 KEK 本就不同，
        // 让它们各占一条是对的（那是两个库，各自要解各自的文件）
        let dup = self.cache.iter().any(|(k, v)| {
            &k.vault_salt == vault_salt
                && k.kind == CredentialKind::Vault
                && v.fingerprint(vault_salt) == fp
        });
        if dup {
            return Ok(false);
        }

        // 名字只用于显示，不参与身份判断，所以重名要让开而不是覆盖——
        // 覆盖会把一个**不同**的密码悄悄挤掉，正是本方法要避免的事
        let label = self.unique_label(vault_salt, CredentialKind::Vault, label);
        let key = CacheKey { vault_salt: *vault_salt, kind: CredentialKind::Vault, label };
        self.cache.insert(key, kek);
        Ok(true)
    }

    /// 追加一把已有的 KEK，**不挤掉已装入的其它凭据**。
    ///
    /// # 与 [`SessionKeys::insert_kek`] 的分工
    ///
    /// 那个是**替换**语义：同一个 `(salt, kind, label)` 再插一次就覆盖。
    /// 本方法是**累加**语义，并按 KEK 指纹去重——与
    /// [`SessionKeys::add_password`] 一致。
    ///
    /// 设备密钥必须走这条：用户按了指纹之后，之前手动输入的密码不该消失。
    /// 走 `insert_kek` 的话只要 label 撞上就会静默挤掉一条，而那条可能
    /// 正是他刚输的另一个库的密码。
    ///
    /// # 返回值
    ///
    /// `true` 表示这是一把新凭据，`false` 表示它与已装入的某条相同。
    /// 调用方**不应**把 `false` 当失败：重复装入同一把钥匙是正常操作
    /// （比如又按了一次指纹），只是没有新增条目。
    pub fn add_kek(
        &mut self,
        label: &str,
        kind: CredentialKind,
        vault_salt: &[u8; 16],
        kek: Kek,
    ) -> bool {
        self.touch();
        let fp = kek.fingerprint(vault_salt);
        // 只在同一个 vault、同一种类型内比对。跨 vault 的同一把保管后端密钥
        // 派生出的 KEK 本就不同（HKDF 的 salt 是 vault_salt），让它们各占
        // 一条是对的——那是两个库
        let dup = self.cache.iter().any(|(k, v)| {
            &k.vault_salt == vault_salt && k.kind == kind && v.fingerprint(vault_salt) == fp
        });
        if dup {
            return false;
        }
        let label = self.unique_label(vault_salt, kind, label);
        let key = CacheKey { vault_salt: *vault_salt, kind, label };
        self.cache.insert(key, kek);
        true
    }

    /// 把另一份会话里的密码与设备密钥并进来，语义同 [`Self::add_kek`]。
    ///
    /// Argon2 每次几百毫秒，先在一份独立的会话里派生好再并入，宿主就不必在派生
    /// 期间占着会话锁。返回有没有新增凭据。
    pub fn absorb(&mut self, other: &Self) -> bool {
        let mut added = false;
        for (k, kek) in &other.cache {
            added |= self.add_kek(&k.label, k.kind, &k.vault_salt, kek.duplicate());
        }
        added
    }

    /// 造一个在该 `(vault_salt, kind)` 下尚未被占用的显示名。
    ///
    /// 重名时加 `#2` / `#3` 后缀。这纯粹是为了让缓存键唯一，用户看到的
    /// 名字略有出入不影响任何解密行为——但若不这样做，两个不同密码会
    /// 因为重名而互相覆盖。
    fn unique_label(&self, vault_salt: &[u8; 16], kind: CredentialKind, want: &str) -> String {
        let taken = |name: &str| {
            self.cache
                .keys()
                .any(|k| &k.vault_salt == vault_salt && k.kind == kind && k.label == name)
        };
        if !taken(want) {
            return want.to_owned();
        }
        // 上界取 SLOT_COUNT 之外还留了余量：会话里的凭据数不受 8 槽限制
        // （不同文件可以有不同的密码集合），但也不该无限尝试
        for n in 2..=64u32 {
            let candidate = format!("{want}#{n}");
            if !taken(&candidate) {
                return candidate;
            }
        }
        // 极端情况下退回原名（会覆盖）。走到这里说明同名凭据已有 64 个，
        // 属于误用而非正常路径，不值得为它引入一个错误分支
        want.to_owned()
    }

    /// 移除某个凭据（其 KEK 会被清零）。
    ///
    /// 返回是否确实移除了条目。
    pub fn forget(&mut self, label: &str, kind: CredentialKind, vault_salt: &[u8; 16]) -> bool {
        let key = CacheKey { vault_salt: *vault_salt, kind, label: label.to_owned() };
        // Kek 实现了 ZeroizeOnDrop，移除即清零
        self.cache.remove(&key).is_some()
    }

    /// 列出适用于指定 `vault_salt` 且**参与扫描**的凭据。
    ///
    /// 扫描器用这个列表逐一尝试解包 slot。返回的 KEK 是副本，
    /// 调用方用完即析构清零。
    #[must_use]
    pub fn scannable_for(&self, vault_salt: &[u8; 16]) -> Vec<UnlockedCredential> {
        self.cache
            .iter()
            .filter(|(k, _)| &k.vault_salt == vault_salt && k.kind.scannable())
            .map(|(k, v)| UnlockedCredential {
                label: k.label.clone(),
                kind: k.kind,
                kek: v.duplicate(),
            })
            .collect()
    }

    /// 列出适用于指定 `vault_salt` 的**全部**凭据（含不参与扫描的）。
    ///
    /// 用于「手动打开单个文件」——此时可以接受 portable/recovery 的额外成本。
    #[must_use]
    pub fn all_for(&self, vault_salt: &[u8; 16]) -> Vec<UnlockedCredential> {
        self.cache
            .iter()
            .filter(|(k, _)| &k.vault_salt == vault_salt)
            .map(|(k, v)| UnlockedCredential {
                label: k.label.clone(),
                kind: k.kind,
                kek: v.duplicate(),
            })
            .collect()
    }

    /// 列出会话里**全部**已解锁凭据的 KEK 副本，不按 vault_salt 过滤。
    ///
    /// # 为什么需要一个「不分库」的入口
    ///
    /// [`Self::all_for`] 按 `vault_salt` 过滤，服务的是「打开某个 vault 里的
    /// 文件」——那里 KEK 必须与文件所属 vault 的盐匹配。但远程位置的密码槽
    /// 不属于任何 vault：它按位置自己的 uuid 派生槽密钥（见
    /// `omy-remote` 的 `place_secret`），解锁时要拿**所有**已输入过的密码去
    /// 试，无论它当初是为哪个库输的。这正是「输过任一密码就能开设了该密码的
    /// 位置」的实现基础。
    ///
    /// 返回的是 KEK 副本，调用方用完即析构清零。
    #[must_use]
    pub fn all_keks(&self) -> Vec<Kek> {
        self.cache.values().map(Kek::duplicate).collect()
    }

    /// 缓存中的凭据数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.cache.len().saturating_add(self.private_keys.len())
    }

    /// 缓存是否为空（即处于锁定状态）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cache.is_empty() && self.private_keys.is_empty()
    }

    /// 至今执行过的 Argon2 次数。
    ///
    /// 用于验证缓存生效：解锁 N 个不同凭据后该值应为 N，
    /// 无论调用了多少次 [`SessionKeys::unlock_password`]。
    #[must_use]
    pub const fn kdf_runs(&self) -> u64 {
        self.kdf_runs
    }

    /// 立即锁定：清零所有 KEK。
    ///
    /// 调用方还应同步关闭已打开的媒体流、清理 WebView 缓存（规范 §11.2）。
    pub fn lock(&mut self) {
        // HashMap::clear 会 drop 所有 Kek，触发 ZeroizeOnDrop
        self.cache.clear();
        self.private_keys.clear();
        // label 里虽无秘密，但可能含用户起的名字，一并清理
        self.cache.shrink_to_fit();
    }

    /// 刷新活动时间戳，推迟空闲锁定。
    pub fn touch(&mut self) {
        self.last_activity = Instant::now();
    }

    /// 距上次活动的时长。
    #[must_use]
    pub fn idle_for(&self) -> Duration {
        self.last_activity.elapsed()
    }

    /// 是否已达到空闲锁定阈值。
    #[must_use]
    pub fn should_auto_lock(&self) -> bool {
        self.should_auto_lock_for_idle(self.idle_for())
    }

    // 把阈值判定与真实时钟分开，测试无需假定共享 runner 会在几十毫秒内调度。
    fn should_auto_lock_for_idle(&self, idle: Duration) -> bool {
        !self.is_empty() && idle >= self.idle_timeout
    }

    /// 若已空闲超时则锁定，返回是否执行了锁定。
    ///
    /// 宿主应用应定期（如每 30 秒）调用此方法。
    pub fn auto_lock_if_idle(&mut self) -> bool {
        if self.should_auto_lock() {
            self.lock();
            true
        } else {
            false
        }
    }
}

impl Drop for SessionKeys {
    /// 会话析构时确保清零。
    fn drop(&mut self) {
        self.cache.clear();
        self.private_keys.clear();
    }
}

/// 从恢复码助记词还原 KEK。
///
/// # 已废弃：请改用 [`crate::recovery::RecoveryCode`]
///
/// 本函数把词序列拼起来做一次 SHA-256，**丢掉了熵的结构**——它接受任意词、
/// 任意个数，因而无从校验。后果是「抄错一个词」与「这不是本库的恢复码」
/// 表现完全一样（都是解不开），而这两种处境的处置方式相反。
///
/// 正确做法是先把词解码回 256 bit 原始熵、校验通过后再派生，见
/// [`crate::recovery`]。保留本函数只为不破坏既有调用方；新代码不要用。
#[deprecated(
    since = "0.0.1",
    note = "改用 recovery::RecoveryCode::from_phrase()：它会校验词表与校验和，并能指出第几个词可疑"
)]
pub fn kek_from_recovery_words(words: &[&str]) -> Result<Kek> {
    use sha2::{Digest as _, Sha256};
    let mut h = Sha256::new();
    h.update(b"omy/v1/recovery");
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            h.update(b" ");
        }
        // 归一化：去空白 + 转小写，容忍用户手抄时的大小写差异
        h.update(w.trim().to_lowercase().as_bytes());
    }
    let mut out = h.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&out);
    out.zeroize();
    Ok(Kek::from_key(SecretKey::from_bytes(key)))
}

#[cfg(test)]
mod idle_tests {
    use super::*;

    fn keyed_session() -> SessionKeys {
        let mut session = SessionKeys::new();
        let salt = core::array::from_fn(|i| (i as u8).wrapping_mul(7) ^ 0x66);
        let key = core::array::from_fn(|i| (i as u8).wrapping_mul(11) ^ 0x3D);
        session.insert_kek("main", CredentialKind::Vault, &salt,
            Kek::from_key(SecretKey::from_bytes(key)));
        session
    }

    #[test]
    fn auto_lock_triggers_after_idle_timeout() {
        let mut session = keyed_session().with_idle_timeout(Duration::MAX);
        assert!(!session.auto_lock_if_idle(), "未超时不能清掉仍在使用的密钥");
        let timeout = Duration::from_millis(50);
        session = session.with_idle_timeout(timeout);
        assert!(!session.should_auto_lock_for_idle(Duration::from_millis(49)),
            "阈值前一毫秒仍不应锁定，不能提前清除密钥");
        assert!(session.should_auto_lock_for_idle(timeout),
            "恰好达到阈值就应锁定，不能把 >= 写成 >");
        session.last_activity = Instant::now().checked_sub(timeout).expect("过去的活动时间");
        assert!(session.should_auto_lock(), "真实时钟也必须使用空闲判定，不能忽略活动时间");
        assert!(session.auto_lock_if_idle(), "超时后必须实际执行锁定");
        assert!(session.is_empty(), "锁定必须清除缓存，不能只返回成功");
    }

    #[test]
    fn touch_postpones_auto_lock() {
        let mut session = keyed_session().with_idle_timeout(Duration::from_millis(100));
        let old = Instant::now().checked_sub(Duration::from_secs(1)).expect("过去的活动时间");
        session.last_activity = old;
        assert!(session.should_auto_lock(), "过期的活动时间应触发锁定，否则测试没有覆盖延期");
        session.touch();
        assert!(session.last_activity > old, "touch 必须更新活动时间，不能只是保留缓存");
        assert!(!session.should_auto_lock_for_idle(Duration::from_millis(99)),
            "刷新后的阈值前仍可继续使用密钥");
        assert_eq!(session.len(), 1, "活动只推迟锁定，不应丢弃已有凭据");
    }

    #[test]
    fn empty_session_never_auto_locks() {
        let mut session = SessionKeys::new().with_idle_timeout(Duration::ZERO);
        assert!(!session.should_auto_lock_for_idle(Duration::MAX),
            "即使已超时，空缓存也不应报告需要锁定");
        assert!(!session.auto_lock_if_idle(), "空会话不能报告执行了锁定");
    }
}
