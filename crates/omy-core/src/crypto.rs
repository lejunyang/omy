//! 密码学层：两级 KDF、AEAD 抽象、密钥材料的安全擦除。
//!
//! # 两级 KDF 是可行性前提，不是优化
//!
//! 规范要求「给定 N 个密码，快速判断某文件是否匹配」。实测（见验证报告 §3.2）：
//!
//! | 操作 | 耗时 |
//! |---|---|
//! | Argon2id (m=64MiB, t=3) | ~180 ms |
//! | HKDF-SHA256 | ~13 µs |
//! | 比值 | ~13,700× |
//!
//! 若每个文件都跑一次 Argon2，扫描 10,000 个文件需要约 2.5 小时；两级 KDF 下约 3.4 秒。
//! 所以 `Kek` 必须在**会话内缓存**，绝不能每文件重新派生。
//!
//! # 域分隔
//!
//! 四种用途的子密钥使用互不相同的 HKDF `info`，确保任一密钥泄露不影响其它用途：
//!
//! - slot 包裹密钥：`"omy/v1/slot" || u16le(slot_index)`，salt = `file_uuid`
//! - 载荷密钥：`"omy/v1/payload"`，salt = `file_uuid`
//! - 头部 MAC 密钥：`"omy/v1/header-mac"`，salt = `file_uuid`
//! - TLV 密钥：`"omy/v1/tlv" || u16le(tlv_type)`，salt = 空

use crate::error::{Error, Result};
use aes_gcm::Aes256Gcm;
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// HKDF info 前缀：slot 包裹密钥。
const INFO_SLOT: &[u8] = b"omy/v1/slot";
/// HKDF info：载荷密钥。
const INFO_PAYLOAD: &[u8] = b"omy/v1/payload";
/// HKDF info：头部 MAC 密钥。
const INFO_HEADER_MAC: &[u8] = b"omy/v1/header-mac";
/// HKDF info 前缀：TLV 密钥。
const INFO_TLV: &[u8] = b"omy/v1/tlv";
/// HKDF info：会话内区分不同 KEK 的指纹。
///
/// 与上面四个的关键区别：**它派生出的不是密钥，而是一个允许比较的标识**。
/// 单独一个 info 串是为了让它与任何真实子密钥落在不同的域里——万一指纹
/// 泄露（它本就是用来在内存里传递比较的），也推不出任何解密用的密钥。
const INFO_FINGERPRINT: &[u8] = b"omy/v1/kek-fingerprint";

/// slot info 缓冲区长度：前缀 + u16 序号。
const SLOT_INFO_LEN: usize = INFO_SLOT.len() + 2;
/// TLV info 缓冲区长度：前缀 + u16 类型号。
const TLV_INFO_LEN: usize = INFO_TLV.len() + 2;

// 这些长度由 info 串推导而来。若 info 串变更，缓冲区自动跟随，
// 不会出现硬编码长度与实际前缀不符导致的静默错误。
const _: () = assert!(SLOT_INFO_LEN == 13, "omy/v1/slot 长度应为 11");
const _: () = assert!(TLV_INFO_LEN == 12, "omy/v1/tlv 长度应为 10");

/// 对称密钥长度（字节）。
pub const KEY_LEN: usize = 32;
/// AEAD 认证标签长度（字节）。
pub const TAG_LEN: usize = 16;
/// 参考实现使用的 nonce 长度（ChaCha20-Poly1305 / AES-GCM 均为 12）。
pub const NONCE_LEN: usize = 12;

/// 32 字节密钥材料，析构时自动擦除。
///
/// 刻意不实现 `Copy`/`Clone`，避免密钥在栈上留下无法追踪的副本；确实需要复制时用
/// [`SecretKey::duplicate`]，让复制行为在代码中显式可见。
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SecretKey([u8; KEY_LEN]);

impl SecretKey {
    /// 由原始字节构造。
    #[must_use]
    pub const fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// 借出底层字节。
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }

    /// 显式复制。命名刻意不叫 `clone`，以便审计时能搜出所有密钥复制点。
    #[must_use]
    pub fn duplicate(&self) -> Self {
        Self(self.0)
    }

    /// 生成随机密钥。
    #[must_use]
    pub fn random() -> Self {
        let mut k = [0u8; KEY_LEN];
        crate::util::fill_random(&mut k);
        Self(k)
    }
}

impl core::fmt::Debug for SecretKey {
    /// 刻意不打印密钥内容，避免日志泄露。
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("SecretKey(<redacted>)")
    }
}

/// 库主密钥（Key Encryption Key）。
///
/// 由 `Argon2id(密码, vault_salt)` 派生，**每密码每会话只应派生一次**，
/// 之后用 [`Kek::derive_slot_key`] 等方法为每个文件微秒级派生子密钥。
#[derive(Debug)]
pub struct Kek(SecretKey);

impl Kek {
    /// 由已有的 32 字节密钥材料构造（如从 OS 密钥库取出的设备密钥、或恢复码）。
    #[must_use]
    pub const fn from_key(key: SecretKey) -> Self {
        Self(key)
    }

    /// 借出底层密钥。
    #[must_use]
    pub const fn as_key(&self) -> &SecretKey {
        &self.0
    }

    /// 显式复制。
    ///
    /// 命名与 [`SecretKey::duplicate`] 一致，刻意不实现 `Clone`——这样审计时
    /// 能搜出所有 KEK 复制点。扫描器需要它把会话缓存中的 KEK 传给解包函数。
    #[must_use]
    pub fn duplicate(&self) -> Self {
        Self(self.0.duplicate())
    }

    /// 用 Argon2id 从密码派生 KEK。
    ///
    /// # 开销
    ///
    /// 这是**故意慢**的操作（默认参数约 180 ms）。调用方必须缓存结果，
    /// 不得在循环中对每个文件重复调用。
    ///
    /// # Errors
    ///
    /// Argon2 参数非法、超出解析上界，或内存不够时返回 [`Error::KeyDerivation`]。
    pub fn from_password(password: &[u8], vault_salt: &[u8], params: Argon2Params) -> Result<Self> {
        use argon2::{Algorithm, Argon2, Version};

        params.check_limits().map_err(|_| Error::KeyDerivation {
            reason: "Argon2 parameters exceed the supported range",
        })?;
        let p = argon2::Params::new(params.m_kib, params.t, params.p, Some(KEY_LEN))
            .map_err(|_| Error::KeyDerivation { reason: "invalid Argon2 parameters" })?;
        let a2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, p);

        // 自己分配工作内存：`hash_password_into` 内部用 `vec!`，分配失败会直接
        // abort 整个进程。合法的高强度档要 1 GiB，32 位手机上确实可能给不出来，
        // 那时应当报错，而不是让应用消失
        let need = a2.params().block_count();
        let mut blocks: Vec<argon2::Block> = Vec::new();
        blocks
            .try_reserve_exact(need)
            .map_err(|_| Error::KeyDerivation { reason: "not enough memory for Argon2" })?;
        blocks.resize(need, argon2::Block::default());

        let mut out = [0u8; KEY_LEN];
        a2.hash_password_into_with_memory(password, vault_salt, &mut out, &mut blocks)
            .map_err(|_| Error::KeyDerivation { reason: "Argon2 hashing failed" })?;
        Ok(Self(SecretKey::from_bytes(out)))
    }

    /// 派生 vault 级的目录名加密密钥（树形模式，文档 05 §3.3）。
    ///
    /// `salt = vault_salt`，`info` 由调用方给出（见
    /// [`crate::dirname::DirnameKey::derive`]）。
    ///
    /// # 为什么 salt 是 vault_salt 而不是 file_uuid
    ///
    /// 目录名不属于任何单个文件，没有 file_uuid 可用。用 vault_salt 的
    /// 副作用是**目录结构的可见性绑定整个 vault**：能解开 vault 的任一
    /// 密码都能看到完整目录树，无法按 slot 区分权限。这是树形模式的固有
    /// 约束，UI 必须告知用户。
    #[must_use]
    pub fn derive_dirname_key(&self, vault_salt: &[u8; 16], info: &[u8]) -> SecretKey {
        hkdf_expand(self.0.as_bytes(), vault_salt, info)
    }

    /// 派生第 `slot_index` 个 key slot 的包裹密钥。
    ///
    /// `info = "omy/v1/slot" || u16le(slot_index)`，`salt = file_uuid`
    #[must_use]
    pub fn derive_slot_key(&self, file_uuid: &[u8; 16], slot_index: u16) -> SecretKey {
        let mut info = [0u8; SLOT_INFO_LEN];
        let (prefix, suffix) = info.split_at_mut(INFO_SLOT.len());
        prefix.copy_from_slice(INFO_SLOT);
        suffix.copy_from_slice(&slot_index.to_le_bytes());
        hkdf_expand(self.0.as_bytes(), file_uuid, &info)
    }

    /// 派生该 KEK 的会话内指纹，用于判断两个 KEK 是否相同。
    ///
    /// # 为什么需要它
    ///
    /// 会话要同时装多个密码，就必须回答「刚输的这个，是不是已经装过的那个」。
    /// 直接比较 KEK 字节是可以的，但那要求把密钥本身搬来搬去做相等比较；
    /// 而按名字比较又不成立——同一个密码可以被起两个名字，不同密码也可以
    /// 重名（上一轮「`label` 让同一个密码被算成两条凭据」正是后者）。
    ///
    /// # 为什么不能落盘
    ///
    /// 指纹是**密码的稳定标识**：同一密码在同一 vault 下恒为同一值。写进
    /// 磁盘就等于给攻击者一个离线可比对的口令哈希——他能据此判断两个库是不是
    /// 同一个密码、能拿字典逐个比对候选密码，而 Argon2 那几百毫秒的代价
    /// 在这里完全不起作用（KEK 已经是派生结果，指纹只是一次 HKDF）。
    ///
    /// 所以它**只允许在内存里存在**，不得写入任何文件、日志或 IPC 响应。
    ///
    /// # 为什么 salt 是 vault_salt
    ///
    /// 让指纹天然绑定 vault。同一密码在不同 vault 下 KEK 本就不同，指纹也就
    /// 不同——这与缓存键必须含 `vault_salt` 是同一个道理，避免跨库误判成
    /// 「已经装过了」。
    #[must_use]
    pub fn fingerprint(&self, vault_salt: &[u8; 16]) -> [u8; KEY_LEN] {
        let k = hkdf_expand(self.0.as_bytes(), vault_salt, INFO_FINGERPRINT);
        *k.as_bytes()
    }
}

/// 文件加密密钥（File Encryption Key）。
///
/// 每个文件独立随机生成，被各个 key slot 包裹。所有文件级子密钥都由它派生。
#[derive(Debug)]
pub struct Fek(SecretKey);

impl Fek {
    /// 生成随机 FEK。
    #[must_use]
    pub fn random() -> Self {
        Self(SecretKey::random())
    }

    /// 由原始字节构造。
    #[must_use]
    pub const fn from_key(key: SecretKey) -> Self {
        Self(key)
    }

    /// 借出底层密钥。
    #[must_use]
    pub const fn as_key(&self) -> &SecretKey {
        &self.0
    }

    /// 派生载荷加密密钥。
    #[must_use]
    pub fn derive_payload_key(&self, file_uuid: &[u8; 16]) -> SecretKey {
        hkdf_expand(self.0.as_bytes(), file_uuid, INFO_PAYLOAD)
    }

    /// 派生头部 MAC 密钥。
    #[must_use]
    pub fn derive_header_mac_key(&self, file_uuid: &[u8; 16]) -> SecretKey {
        hkdf_expand(self.0.as_bytes(), file_uuid, INFO_HEADER_MAC)
    }

    /// 派生某个 TLV 类型的加密密钥。
    ///
    /// 注意 `salt` 为**空**（规范 §4.3），与其它派生不同。
    #[must_use]
    pub fn derive_tlv_key(&self, tlv_type: u16) -> SecretKey {
        let mut info = [0u8; TLV_INFO_LEN];
        let (prefix, suffix) = info.split_at_mut(INFO_TLV.len());
        prefix.copy_from_slice(INFO_TLV);
        suffix.copy_from_slice(&tlv_type.to_le_bytes());
        hkdf_expand(self.0.as_bytes(), &[], &info)
    }
}

/// 从任意一把已有密钥再派生一把，用于给同一份秘密划分用途域。
///
/// 存在的理由：一个密钥只该服务一个用途。`DirKey` 既要给目录名做 AEAD，
/// 又要加密槽位目录，直接两处复用时一处的 nonce 复用会波及另一处。
///
/// `info` 必须在全局唯一，否则两个用途会派生出同一把密钥，等于没分。
#[must_use]
pub fn derive_from_secret(key: &SecretKey, salt: &[u8; 16], info: &[u8]) -> SecretKey {
    hkdf_expand(key.as_bytes(), salt, info)
}

/// HKDF-SHA256 提取加扩展，输出 32 字节。
fn hkdf_expand(ikm: &[u8], salt: &[u8], info: &[u8]) -> SecretKey {
    let hk = Hkdf::<Sha256>::new(Some(salt), ikm);
    let mut out = [0u8; KEY_LEN];
    // 32 字节远小于 SHA-256 的 255*32 上限，不可能失败
    hk.expand(info, &mut out)
        .unwrap_or_else(|_| unreachable!("HKDF output length 32 is always valid"));
    SecretKey::from_bytes(out)
}

/// Argon2id 参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Argon2Params {
    /// 内存成本（KiB）。
    pub m_kib: u32,
    /// 迭代次数。
    pub t: u32,
    /// 并行度。
    pub p: u32,
}

impl Argon2Params {
    /// 移动端档位：m=32 MiB, t=4。
    pub const MOBILE: Self = Self { m_kib: 32 * 1024, t: 4, p: 1 };
    /// 交互档位（默认）：m=64 MiB, t=3。约 180 ms。
    pub const INTERACTIVE: Self = Self { m_kib: 64 * 1024, t: 3, p: 1 };
    /// 中等档位：m=256 MiB, t=4。
    pub const MODERATE: Self = Self { m_kib: 256 * 1024, t: 4, p: 1 };
    /// 高强度档位：m=1 GiB, t=4。移动端可能无法完成。
    pub const SENSITIVE: Self = Self { m_kib: 1024 * 1024, t: 4, p: 1 };

    /// 测试向量使用的弱参数。
    ///
    /// # 警告
    ///
    /// 仅用于复现测试向量，**生产环境禁用**。
    pub const TEST_WEAK: Self = Self { m_kib: 64, t: 1, p: 1 };

    /// 参数来自不可信的文件时，确认它没有超出解析上界。
    ///
    /// # Errors
    ///
    /// 超出 [`crate::header::parse_limits`] 时返回 [`Error::MalformedHeader`]。
    pub fn check_limits(self) -> Result<()> {
        use crate::header::parse_limits as lim;
        let work = u64::from(self.m_kib).saturating_mul(u64::from(self.t));
        if self.m_kib > lim::MAX_ARGON2_M_KIB
            || work > lim::MAX_ARGON2_WORK
            || self.p > lim::MAX_ARGON2_P
        {
            return Err(Error::MalformedHeader {
                reason: "Argon2 parameters exceed the parse limit",
            });
        }
        Ok(())
    }
}

impl Default for Argon2Params {
    fn default() -> Self {
        Self::INTERACTIVE
    }
}

/// AEAD 算法选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CipherId {
    /// ChaCha20-Poly1305（RFC 8439），12 字节 nonce。
    ///
    /// 参考实现与测试向量使用此算法。生产默认为 XChaCha20-Poly1305（24 字节 nonce），
    /// 目前尚未实现，见 `docs/research/02-file-format-spec.md` §5.2 的说明。
    ChaCha20Poly1305 = 1,
    /// AES-256-GCM。有 AES-NI 硬件加速时更快。
    Aes256Gcm = 2,
}

impl CipherId {
    /// 由 header 中的数值解析。
    ///
    /// # Errors
    ///
    /// 未知取值时返回 [`Error::MalformedHeader`]。
    pub const fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::ChaCha20Poly1305),
            2 => Ok(Self::Aes256Gcm),
            _ => Err(Error::MalformedHeader { reason: "unknown cipher_id" }),
        }
    }

    /// AEAD 加密。输出为 `密文 || tag`。
    ///
    /// # Errors
    ///
    /// 底层 AEAD 失败时返回错误（正常输入下不会发生）。
    pub fn encrypt(
        self,
        key: &SecretKey,
        nonce: &[u8; NONCE_LEN],
        plaintext: &[u8],
        aad: &[u8],
    ) -> Result<Vec<u8>> {
        let payload = Payload { msg: plaintext, aad };
        match self {
            Self::ChaCha20Poly1305 => {
                let c = ChaCha20Poly1305::new(key.as_bytes().into());
                c.encrypt(nonce.into(), payload)
            }
            Self::Aes256Gcm => {
                let c = Aes256Gcm::new(key.as_bytes().into());
                c.encrypt(nonce.into(), payload)
            }
        }
        .map_err(|_| Error::KeyDerivation { reason: "AEAD encryption failed" })
    }

    /// AEAD 解密。输入为 `密文 || tag`。
    ///
    /// 认证失败时返回 `Ok(None)`，让调用方区分「密码不对」和「真的坏了」——
    /// 这在扫描场景下很关键：试错密码是正常流程，不该当作错误处理。
    ///
    /// # Errors
    ///
    /// 目前不返回 `Err`，签名保留以便未来扩展。
    pub fn decrypt(
        self,
        key: &SecretKey,
        nonce: &[u8; NONCE_LEN],
        ciphertext: &[u8],
        aad: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let payload = Payload { msg: ciphertext, aad };
        let r = match self {
            Self::ChaCha20Poly1305 => {
                let c = ChaCha20Poly1305::new(key.as_bytes().into());
                c.decrypt(nonce.into(), payload)
            }
            Self::Aes256Gcm => {
                let c = Aes256Gcm::new(key.as_bytes().into());
                c.decrypt(nonce.into(), payload)
            }
        };
        Ok(r.ok())
    }
}

/// 构造载荷块的 nonce。
///
/// ```text
/// nonce(i) = base_nonce(7B) || u32be(i) || final_flag(1B)
/// ```
///
/// `u32be(i)` 是**全格式唯一使用大端序**的地方，遵循 STREAM 构造惯例。
/// `final_flag` 用于防截断攻击：删掉尾部块后，新的「最后一块」flag 不匹配，解密必然失败。
#[must_use]
pub fn chunk_nonce(base_nonce: &[u8; 7], index: u32, is_final: bool) -> [u8; NONCE_LEN] {
    let mut n = [0u8; NONCE_LEN];
    n[..7].copy_from_slice(base_nonce);
    n[7..11].copy_from_slice(&index.to_be_bytes());
    n[11] = u8::from(is_final);
    n
}

/// 构造载荷块的 AAD。
///
/// ```text
/// aad(i) = file_uuid(16B) || u32be(i)
/// ```
///
/// 绑定文件身份防跨文件块移植，绑定块序号防块重排。
#[must_use]
pub fn chunk_aad(file_uuid: &[u8; 16], index: u32) -> [u8; 20] {
    let mut a = [0u8; 20];
    a[..16].copy_from_slice(file_uuid);
    a[16..].copy_from_slice(&index.to_be_bytes());
    a
}

/// key slot 与 TLV 使用的全零 nonce。
///
/// 安全性依据：每个 slot 的包裹密钥由 `(KEK, file_uuid, slot_index)` 唯一确定，
/// 每个 TLV 密钥由 `(FEK, tlv_type)` 唯一确定，因此同一密钥永不重复使用，
/// 零 nonce 不会导致 nonce 复用。
///
/// 前提是这把密钥**只加密一次**。同一个对象里会被改写的内容（槽位目录）不满足
/// 这一条，改写时用 [`seal_rewritable`]。
pub const ZERO_NONCE: [u8; NONCE_LEN] = [0u8; NONCE_LEN];

/// [`seal_rewritable`] 比明文多出的字节数，与 AEAD 标签一样长。
pub const REWRITABLE_OVERHEAD: usize = 16;

/// 加密会在原地反复改写的小块内容（目前只有槽位目录）。
///
/// 改写时密钥不变，又没有地方存新的随机数：文件头的长度是写死的，多一个字节就得
/// 重写整个文件。继续用零 nonce 的话，拿到改写前后两个版本的人把密文一异或，就
/// 得到两份明文的差，能看出哪个槽加了人、哪个槽删了人。
///
/// 所以用 SIV 的构造：标签由明文算出，密钥流再由标签派生。
///
/// ```text
/// tag = HMAC-SHA256(K1, plaintext)[..16]
/// ct  = tag || plaintext XOR HKDF(K2, salt=tag)
/// ```
///
/// 内容不同则标签不同、密钥流也不同；内容相同则密文相同，只泄露「没有变化」。
/// 输出与 AEAD 等长，可以原地替换。
///
/// # Errors
///
/// 明文长到 HKDF 给不出那么多密钥流（约 8 KB）时返回。
pub fn seal_rewritable(key: &SecretKey, plaintext: &[u8]) -> Result<Vec<u8>> {
    let tag = rewritable_tag(key, plaintext);
    let mut out = tag.to_vec();
    out.extend_from_slice(plaintext);
    xor_rewritable(key, &tag, out.get_mut(REWRITABLE_OVERHEAD..).unwrap_or_default())?;
    Ok(out)
}

/// 解开 [`seal_rewritable`] 的输出。认证失败返回 `None`。
#[must_use]
pub fn open_rewritable(key: &SecretKey, sealed: &[u8]) -> Option<Vec<u8>> {
    use subtle::ConstantTimeEq;
    let (tag, body) = sealed.split_at_checked(REWRITABLE_OVERHEAD)?;
    let mut plain = body.to_vec();
    xor_rewritable(key, tag, &mut plain).ok()?;
    bool::from(rewritable_tag(key, &plain).ct_eq(tag)).then_some(plain)
}

fn rewritable_tag(key: &SecretKey, plaintext: &[u8]) -> [u8; REWRITABLE_OVERHEAD] {
    // 不直接拿 key 算：它同时是零 nonce 那次加密的密钥，两种用途要分开
    let mac = header_mac(&derive_from_secret(key, &[0u8; 16], b"omy/v1/rewritable-mac"), plaintext);
    let mut tag = [0u8; REWRITABLE_OVERHEAD];
    tag.iter_mut().zip(mac).for_each(|(t, m)| *t = m);
    tag
}

fn xor_rewritable(key: &SecretKey, tag: &[u8], data: &mut [u8]) -> Result<()> {
    let mut stream = zeroize::Zeroizing::new(vec![0u8; data.len()]);
    Hkdf::<Sha256>::new(Some(tag), key.as_bytes())
        .expand(b"omy/v1/rewritable-stream", &mut stream)
        .map_err(|_| Error::MalformedHeader { reason: "rewritable block too long" })?;
    data.iter_mut().zip(stream.iter()).for_each(|(d, k)| *d ^= k);
    Ok(())
}

/// 计算头部 HMAC-SHA256。
///
/// 覆盖 `fixed_header || slot_area || tlv_blob`，即除 MAC 自身外的全部头部内容。
#[must_use]
pub fn header_mac(mac_key: &SecretKey, covered: &[u8]) -> [u8; 32] {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(mac_key.as_bytes())
        .unwrap_or_else(|_| unreachable!("HMAC accepts any key length"));
    m.update(covered);
    m.finalize().into_bytes().into()
}

/// 以常量时间验证头部 MAC。
///
/// 使用常量时间比较避免时序侧信道泄露 MAC 的正确前缀长度。
#[must_use]
pub fn verify_header_mac(mac_key: &SecretKey, covered: &[u8], expected: &[u8; 32]) -> bool {
    use subtle::ConstantTimeEq;
    header_mac(mac_key, covered).ct_eq(expected).into()
}

/// 计算 BLAKE2b-256 内容哈希。
#[must_use]
pub fn content_hash(data: &[u8]) -> [u8; 32] {
    use blake2::digest::consts::U32;
    use blake2::{Blake2b, Digest};
    let mut h = Blake2b::<U32>::new();
    h.update(data);
    h.finalize().into()
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "测试里 panic 就是断言失败的表达方式")]
mod tests {
    use super::*;

    #[test]
    fn rewritable_blocks_roundtrip_and_reject_tampering() {
        let key = SecretKey::from_bytes(core::array::from_fn(|i| (i as u8).wrapping_mul(7) ^ 0x3D));
        let plain: Vec<u8> = (0..24u8).map(|i| i.wrapping_mul(11)).collect();
        let sealed = seal_rewritable(&key, &plain).unwrap();
        assert_eq!(sealed.len(), plain.len() + REWRITABLE_OVERHEAD);
        assert_eq!(open_rewritable(&key, &sealed), Some(plain.clone()));
        // 每一个字节都要受保护：漏掉一段的话，改密文就能把某个槽改成「空」，
        // 下次加密码会把别人的槽覆盖掉
        for i in 0..sealed.len() {
            let mut bad = sealed.clone();
            if let Some(b) = bad.get_mut(i) {
                *b ^= 1;
            }
            assert_eq!(open_rewritable(&key, &bad), None, "第 {i} 个字节被改了却没发现");
        }
        assert_eq!(open_rewritable(&key, sealed.get(..REWRITABLE_OVERHEAD - 1).unwrap()), None);

        // 只差一个字节，密钥流也要完全不同
        let mut other = plain.clone();
        if let Some(b) = other.last_mut() {
            *b ^= 1;
        }
        let changed = seal_rewritable(&key, &other).unwrap();
        let same = sealed.iter().zip(&changed).filter(|(a, b)| a == b).count();
        assert!(same * 2 < plain.len(), "有 {same} 个字节没变，像是复用了密钥流");
    }
}
