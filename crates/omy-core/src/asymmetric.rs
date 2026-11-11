//! 公钥／私钥与固定容量的密钥访问扩展。
//!
//! 公钥用于封装随机文件／目录密钥；私钥只在解锁会话内存在，绝不进入文件。
//! 每个扩展固定 1 KiB、8 个访问槽，不公开公钥标识或实际数量。公钥清单另用
//! 已解出的对象密钥加密，便于主人管理访问权，不给未解锁者关联不同文件。

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hpke::{Deserializable, Kem as _, OpModeR, OpModeS, Serializable};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::crypto::{CipherId, SecretKey};
use crate::error::{Error, Result};
use crate::util::{Cursor, Writer};

/// 单个文件或目录最多允许的公钥数量；应用保存的密钥对数量不受此限制。
pub const MAX_PUBLIC_KEYS: usize = 8;
/// 整个 TLV 扩展占用 1 KiB，包括 8 字节 TLV 头。
pub const ACCESS_LEN: usize = 1024;
/// 扩展 value 的固定长度。
pub const ACCESS_VALUE_LEN: usize = ACCESS_LEN - crate::tlv::TLV_HEADER_LEN;
/// 一个 HPKE 访问槽：32 字节临时公钥、32 字节密文、16 字节标签。
const WRAP_LEN: usize = 80;
const PREFIX_LEN: usize = 8;
const DIRECTORY_LEN: usize = MAX_PUBLIC_KEYS * 32;
const DIRECTORY_CIPHER_LEN: usize = 12 + DIRECTORY_LEN + 16;
const DIRECTORY_OFFSET: usize = PREFIX_LEN + MAX_PUBLIC_KEYS * WRAP_LEN;
const PREFIX: [u8; PREFIX_LEN] = [1, 0, 32, 0, 1, 0, 3, 0];
type Kem = hpke::kem::X25519HkdfSha256;
type Aead = hpke::aead::ChaCha20Poly1305;
type Kdf = hpke::kdf::HkdfSha256;

fn bad(reason: &'static str) -> Error {
    Error::MalformedTlv { tlv_type: crate::tlv::types::KEY_ACCESS, reason }
}

/// 可公开分享的 X25519 公钥。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PublicKey([u8; 32]);

impl PublicKey {
    /// 从标准的 32 字节编码构造；拒绝全零等无效点。
    pub fn from_bytes(bytes: [u8; 32]) -> Result<Self> {
        // RFC 7748 接受非规范别名，但配置需要唯一身份：同一个点的别名不能
        // 绕过去重，或占满多个访问入口。只接受规范的 little-endian u < p。
        let prime: [u8; 32] = core::array::from_fn(|i| if i == 0 { 237 } else if i == 31 { 127 } else { 255 });
        if bytes.iter().rev().cmp(prime.iter().rev()) != core::cmp::Ordering::Less {
            return Err(bad("noncanonical public key"));
        }
        let key = <Kem as hpke::Kem>::PublicKey::from_bytes(&bytes)
            .map_err(|_| bad("invalid public key"))?;
        // 用真实封装验证低阶点；只验长度会把不可用公钥保存进长期配置。
        hpke::setup_sender::<Aead, Kdf, Kem, _>(&OpModeS::Base, &key, b"omy/key-validation", &mut rand_core::OsRng)
            .map_err(|_| bad("invalid public key point"))?;
        Ok(Self(bytes))
    }

    /// 标准字节编码。
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] { &self.0 }

    /// 用户可复制的公钥文本，含格式前缀与校验码。
    #[must_use]
    pub fn to_text(&self) -> String { encode_key("omy-public-v1:", &self.0) }

    /// 解析公钥文本；抄错时立即拒绝，不等到加密后才发现打不开。
    pub fn from_text(text: &str) -> Result<Self> {
        Self::from_bytes(decode_key("omy-public-v1:", text)?)
    }

    /// 显示用的公钥指纹；不写入未加密的文件访问区。
    #[must_use]
    pub fn fingerprint(&self) -> String {
        crate::util::blake2b_256(&self.0).iter().take(16).map(|b| format!("{b:02x}")).collect()
    }
}

/// 私钥，不实现 Clone；Debug 隐去内容，析构即清零。
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct PrivateKey([u8; 32]);

impl PrivateKey {
    /// 安全随机生成一对密钥的私钥部分。
    #[must_use]
    pub fn generate() -> Self {
        let mut raw = [0u8; 32];
        crate::util::fill_random(&mut raw);
        Self(raw)
    }

    /// 从已有私钥构造。调用方必须保证原始编码没有留在日志或前端返回值中。
    pub fn from_bytes(bytes: [u8; 32]) -> Result<Self> {
        if bytes.iter().all(|b| *b == 0) { return Err(bad("invalid private key")); }
        let key = <Kem as hpke::Kem>::PrivateKey::from_bytes(&bytes)
            .map_err(|_| bad("invalid private key"))?;
        let mut raw = [0u8; 32];
        key.write_exact(&mut raw);
        Ok(Self(raw))
    }

    /// 获取对应公钥。
    pub fn public_key(&self) -> Result<PublicKey> {
        let key = <Kem as hpke::Kem>::PrivateKey::from_bytes(&self.0)
            .map_err(|_| bad("invalid private key"))?;
        let bytes = Kem::sk_to_pk(&key).to_bytes();
        let mut raw = [0u8; 32];
        raw.copy_from_slice(bytes.as_slice());
        Ok(PublicKey(raw))
    }

    /// 为阻塞任务显式复制，任务结束后副本自动清零。
    #[must_use]
    pub fn duplicate(&self) -> Self { Self(self.0) }

    /// 仅供加密备份；返回值自动清零。
    #[must_use]
    pub fn to_text(&self) -> Zeroizing<String> {
        Zeroizing::new(encode_key("omy-private-v1:", &self.0))
    }

    /// 解析私钥文本。
    pub fn from_text(text: &str) -> Result<Self> {
        Self::from_bytes(decode_key("omy-private-v1:", text)?)
    }
}

impl core::fmt::Debug for PrivateKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("PrivateKey(<redacted>)")
    }
}

fn encode_key(prefix: &str, raw: &[u8; 32]) -> String {
    let mut bytes = Zeroizing::new(raw.to_vec());
    let mut input = Zeroizing::new(prefix.as_bytes().to_vec());
    input.extend_from_slice(raw);
    let hash = crate::util::blake2b_256(&input);
    bytes.extend(hash.iter().take(4));
    let mut result = prefix.to_owned();
    URL_SAFE_NO_PAD.encode_string(&*bytes, &mut result);
    result
}

fn decode_key(prefix: &str, text: &str) -> Result<[u8; 32]> {
    let body = text.trim().strip_prefix(prefix).ok_or_else(|| bad("key text has wrong type or version"))?;
    if body.len() != 48 { return Err(bad("key text has wrong length")); }
    let bytes = Zeroizing::new(URL_SAFE_NO_PAD.decode(body).map_err(|_| bad("invalid key encoding"))?);
    let raw = bytes.get(..32).ok_or_else(|| bad("truncated key"))?;
    let mut input = Zeroizing::new(prefix.as_bytes().to_vec());
    input.extend_from_slice(raw);
    let hash = crate::util::blake2b_256(&input);
    if bytes.get(32..) != hash.get(..4) { return Err(bad("key checksum failed")); }
    let mut result = [0u8; 32];
    result.copy_from_slice(raw);
    Ok(result)
}

/// 校验公钥集合：最多八个，重复公钥不占多份也不能静默截断。
pub fn validate_public_keys(keys: &[PublicKey]) -> Result<()> {
    if keys.len() > MAX_PUBLIC_KEYS {
        return Err(Error::TooManySlots { got: keys.len(), max: MAX_PUBLIC_KEYS });
    }
    for (i, key) in keys.iter().enumerate() {
        if keys.iter().take(i).any(|previous| previous == key) {
            return Err(bad("duplicate public key"));
        }
    }
    Ok(())
}

fn context_info(context: &[u8; 16], slot: usize) -> Result<Vec<u8>> {
    let mut info = b"omy/key-access/v1".to_vec();
    info.extend_from_slice(context);
    info.extend_from_slice(&u16::try_from(slot).map_err(|_| bad("invalid access slot"))?.to_le_bytes());
    Ok(info)
}

/// 为文件 FEK 或目录 DK 创建固定 1 KiB 访问区的 value。
///
/// context 是对象唯一标识，不能用路径（移动后路径会变）。不存私钥或明文公钥。
pub fn seal_access(keys: &[PublicKey], secret: &SecretKey, context: &[u8; 16]) -> Result<Vec<u8>> {
    validate_public_keys(keys)?;
    let mut out = Writer::with_capacity(ACCESS_VALUE_LEN);
    out.bytes(&PREFIX);
    let mut directory = Zeroizing::new(vec![0u8; DIRECTORY_LEN]);
    for (i, key) in keys.iter().enumerate() {
        let pk = <Kem as hpke::Kem>::PublicKey::from_bytes(key.as_bytes()).map_err(|_| bad("invalid public key"))?;
        let (enc, mut sender) = hpke::setup_sender::<Aead, Kdf, Kem, _>(
            &OpModeS::Base, &pk, &context_info(context, i)?, &mut rand_core::OsRng,
        ).map_err(|_| bad("public key encapsulation failed"))?;
        let ct = sender.seal(secret.as_bytes(), context).map_err(|_| bad("key access encryption failed"))?;
        out.bytes(enc.to_bytes().as_slice()).bytes(&ct);
        let start = i.saturating_mul(32);
        directory.get_mut(start..start.saturating_add(32)).ok_or_else(|| bad("invalid directory offset"))?.copy_from_slice(key.as_bytes());
    }
    // 空槽的临时公钥也必须是有效 X25519 公钥。直接填随机字节会泄露
    // 哪些槽的最高位不是规范点编码，进而给实际入口数量留下统计信号。
    for _ in keys.len()..MAX_PUBLIC_KEYS {
        let key = PrivateKey::generate();
        out.bytes(key.public_key()?.as_bytes()).random(48);
    }
    let mut nonce = [0u8; 12];
    crate::util::fill_random(&mut nonce);
    let directory_key = crate::crypto::derive_from_secret(secret, context, b"omy/key-access-directory/v1");
    let ct = CipherId::ChaCha20Poly1305.encrypt(&directory_key, &nonce, &directory, context)?;
    out.bytes(&nonce).bytes(&ct);
    out.random(ACCESS_VALUE_LEN.saturating_sub(DIRECTORY_OFFSET.saturating_add(DIRECTORY_CIPHER_LEN)));
    Ok(out.into_vec())
}

/// 未认证输入的有界结构校验，不解读任何加密清单。
pub fn validate_access(value: &[u8]) -> Result<()> {
    if value.len() != ACCESS_VALUE_LEN || value.get(..PREFIX_LEN) != Some(PREFIX.as_slice()) {
        return Err(bad("unsupported or malformed key access extension"));
    }
    Ok(())
}

/// 逐私钥、逐访问槽尝试解开对象密钥。随机空槽与不匹配私钥属于正常失败。
pub fn open_access(value: &[u8], keys: &[PrivateKey], context: &[u8; 16]) -> Result<(SecretKey, usize, usize)> {
    validate_access(value)?;
    for (ki, key) in keys.iter().enumerate() {
        let sk = <Kem as hpke::Kem>::PrivateKey::from_bytes(&key.0).map_err(|_| bad("invalid private key"))?;
        for slot in 0..MAX_PUBLIC_KEYS {
            let start = PREFIX_LEN.saturating_add(slot.saturating_mul(WRAP_LEN));
            let mut cursor = Cursor::new(value.get(start..start.saturating_add(WRAP_LEN)).ok_or_else(|| bad("truncated access slot"))?, "key access");
            let enc = match <Kem as hpke::Kem>::EncappedKey::from_bytes(cursor.take(32)?) { Ok(v) => v, Err(_) => continue };
            let mut receiver = match hpke::setup_receiver::<Aead, Kdf, Kem>(&OpModeR::Base, &sk, &enc, &context_info(context, slot)?) {
                Ok(v) => v, Err(_) => continue,
            };
            if let Ok(plain) = receiver.open(cursor.take(48)?, context) {
                let plain = Zeroizing::new(plain);
                if plain.len() != 32 { continue; }
                let mut raw = [0u8; 32];
                raw.copy_from_slice(&plain);
                return Ok((SecretKey::from_bytes(raw), ki, slot));
            }
        }
    }
    Err(Error::NoMatchingSlot)
}

/// 仅在对象已解锁后读取允许访问的公钥清单。
pub fn public_keys(value: &[u8], secret: &SecretKey, context: &[u8; 16]) -> Result<Vec<PublicKey>> {
    validate_access(value)?;
    let mut cursor = Cursor::new(value.get(DIRECTORY_OFFSET..DIRECTORY_OFFSET.saturating_add(DIRECTORY_CIPHER_LEN)).ok_or_else(|| bad("truncated key directory"))?, "key directory");
    let nonce: [u8; 12] = cursor.take_array()?;
    let key = crate::crypto::derive_from_secret(secret, context, b"omy/key-access-directory/v1");
    let plain = Zeroizing::new(CipherId::ChaCha20Poly1305.decrypt(&key, &nonce, cursor.take(DIRECTORY_LEN + 16)?, context)?.ok_or_else(|| bad("key directory authentication failed"))?);
    let mut keys = Vec::new();
    for raw in plain.as_chunks::<32>().0 {
        if raw.iter().all(|b| *b == 0) { continue; }
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(raw);
        keys.push(PublicKey::from_bytes(bytes)?);
    }
    validate_public_keys(&keys)?;
    Ok(keys)
}
