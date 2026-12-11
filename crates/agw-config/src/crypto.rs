//! `AGWENC1:` 配置加密，与 `crypt.js` 逐字节兼容。
//!
//! 格式（`crypt.js` 头部注释里写的那套，这里是契约）：
//!
//! ```text
//! "AGWENC1:" + base64( salt[16] | iv[12] | authTag[16] | ciphertext )
//! ```
//!
//! * 密钥：`scrypt(passphrase, salt, 32, N=16384, r=8, p=1)` —— 注意 N 是 16384，
//!   也就是 log2N = 14，不是 15，也不是 32768；
//! * 每个文件自带随机 salt 与 iv；
//! * 明文是 UTF-8。
//!
//! 迁移期最容易出事的地方不是算法，而是**参数漂移**：N 改成 32768、把 tag 放到末尾、
//! 或者顺手加个 AAD，都会让线上已经加密的配置变成打不开的乱码。
//! 所以这里的测试不测"能不能解开自己加密的东西"——那测不出兼容性——
//! 而是拿 `crypt.js` 真实产出的向量做已知答案比对。

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;

/// 密文前缀。与 `crypt.js` 的 `MAGIC` 一致。
pub const MAGIC: &str = "AGWENC1:";

const SALT_LEN: usize = 16;
const IV_LEN: usize = 12;
const TAG_LEN: usize = 16;
const HEADER_LEN: usize = SALT_LEN + IV_LEN + TAG_LEN; // 44
/// `crypt.js` 里写的是 `b.length < 45`，即头部之外至少要有 1 字节密文。
const MIN_LEN: usize = HEADER_LEN + 1;

const SCRYPT_LOG_N: u8 = 14;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;
const KEY_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CryptoError {
    /// 前缀不对、base64 坏、或者长度不足 45 字节。
    InvalidFormat,
    /// scrypt 参数或输出长度不合法（正常路径不该出现）。
    Kdf(&'static str),
    /// GCM 认证失败：口令错，或者密文被改过。
    Decrypt,
    /// 解出来不是合法 UTF-8。
    Utf8,
    /// 空明文：加密出来正好 44 字节，卡在格式下限之下，写出去谁也读不回来。
    EmptyPlaintext,
    /// 加密路径的内部错误。
    Encrypt,
}

impl std::fmt::Display for CryptoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidFormat => f.write_str("invalid ciphertext format"),
            Self::Kdf(m) => write!(f, "key derivation failed: {m}"),
            Self::Decrypt => {
                f.write_str("decryption failed (wrong passphrase or tampered ciphertext)")
            }
            Self::Utf8 => f.write_str("plaintext is not valid UTF-8"),
            Self::EmptyPlaintext => f.write_str("refusing to encrypt empty plaintext"),
            Self::Encrypt => f.write_str("encryption failed"),
        }
    }
}

impl std::error::Error for CryptoError {}

/// 是不是加密过的文本（只看前缀，不做校验）。
pub fn is_enc_text(text: &str) -> bool {
    text.starts_with(MAGIC)
}

/// `scrypt(pass, salt, 32, N=16384, r=8, p=1)`。
///
/// 参数写死在常量里，不开放给调用方 —— 一旦允许传参，早晚有人传个 N=15。
pub fn derive_key(pass: &str, salt: &[u8]) -> Result<[u8; KEY_LEN], CryptoError> {
    let params = scrypt::Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P, KEY_LEN)
        .map_err(|_| CryptoError::Kdf("invalid scrypt params"))?;
    let mut out = [0u8; KEY_LEN];
    scrypt::scrypt(pass.as_bytes(), salt, &params, &mut out)
        .map_err(|_| CryptoError::Kdf("scrypt output length"))?;
    Ok(out)
}

/// 解开一段 `AGWENC1:` 文本。
pub fn decrypt_text(enc: &str, pass: &str) -> Result<String, CryptoError> {
    let body = enc.strip_prefix(MAGIC).ok_or(CryptoError::InvalidFormat)?;
    let raw = B64
        .decode(body.trim())
        .map_err(|_| CryptoError::InvalidFormat)?;
    if raw.len() < MIN_LEN {
        return Err(CryptoError::InvalidFormat);
    }

    let salt = &raw[..SALT_LEN];
    let iv = &raw[SALT_LEN..SALT_LEN + IV_LEN];
    let tag = &raw[SALT_LEN + IV_LEN..HEADER_LEN];
    let ct = &raw[HEADER_LEN..];

    let key = derive_key(pass, salt)?;
    let cipher =
        Aes256Gcm::new_from_slice(&key).map_err(|_| CryptoError::Kdf("invalid key length"))?;

    // RustCrypto 的 decrypt 要 ciphertext||tag，而文件格式是 tag 在前
    let mut sealed = Vec::with_capacity(ct.len() + TAG_LEN);
    sealed.extend_from_slice(ct);
    sealed.extend_from_slice(tag);

    let plain = cipher
        .decrypt(
            Nonce::from_slice(iv),
            Payload {
                msg: &sealed,
                aad: b"",
            },
        )
        .map_err(|_| CryptoError::Decrypt)?;

    String::from_utf8(plain).map_err(|_| CryptoError::Utf8)
}

/// 加密，salt 与 iv 由调用方给出。用于测试向量与"已有随机源"的场景。
pub fn encrypt_text_with(
    plain: &str,
    pass: &str,
    salt: &[u8],
    iv: &[u8],
) -> Result<String, CryptoError> {
    if salt.len() != SALT_LEN || iv.len() != IV_LEN {
        return Err(CryptoError::InvalidFormat);
    }
    // 空明文的载荷只有 44 字节（header 全占满、密文 0 字节），
    // 正好落在 crypt.js `b.length < 45` 的下限之外 —— 它自己写出来的东西自己也读不回来。
    if plain.is_empty() {
        return Err(CryptoError::EmptyPlaintext);
    }

    let key = derive_key(pass, salt)?;
    let cipher =
        Aes256Gcm::new_from_slice(&key).map_err(|_| CryptoError::Kdf("invalid key length"))?;

    let sealed = cipher
        .encrypt(
            Nonce::from_slice(iv),
            Payload {
                msg: plain.as_bytes(),
                aad: b"",
            },
        )
        .map_err(|_| CryptoError::Encrypt)?;
    if sealed.len() < TAG_LEN {
        return Err(CryptoError::Encrypt);
    }
    let (ct, tag) = sealed.split_at(sealed.len() - TAG_LEN);

    let mut out = Vec::with_capacity(HEADER_LEN + ct.len());
    out.extend_from_slice(salt);
    out.extend_from_slice(iv);
    out.extend_from_slice(tag);
    out.extend_from_slice(ct);

    Ok(format!("{}{}", MAGIC, B64.encode(&out)))
}

/// 加密，salt 与 iv 随机。
pub fn encrypt_text(plain: &str, pass: &str) -> Result<String, CryptoError> {
    use aes_gcm::aead::rand_core::RngCore;

    let mut salt = [0u8; SALT_LEN];
    let mut iv = [0u8; IV_LEN];
    let mut rng = aes_gcm::aead::OsRng;
    rng.fill_bytes(&mut salt);
    rng.fill_bytes(&mut iv);
    encrypt_text_with(plain, pass, &salt, &iv)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 下面两个向量由仓库里的 crypt.js 用固定 salt/iv 生成（2026-12-11），
    // 不是"我记得应该是这样"，是它真的吐出来的东西。
    const VEC1_PASS: &str = "test-passphrase";
    const VEC1_SALT: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    const VEC1_IV: [u8; 12] = [
        0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b,
    ];
    const VEC1_PLAIN: &str = "{\"a\":1}";
    const VEC1_KEY_HEX: &str = "0b187807fe4e1236792e0393812ba694314477e906294df4114d318162b1f5e9";
    const VEC1_ENC: &str =
        "AGWENC1:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaG8/V7rm15kMa0rugTkHSR0gJLHIeJUqh";

    const VEC2_PASS: &str = "пасс-水妖-🔑";
    const VEC2_SALT: [u8; 16] = [
        0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e,
        0x1f,
    ];
    const VEC2_IV: [u8; 12] = [
        0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x2b,
    ];
    const VEC2_PLAIN: &str = "中文 {\"k\":\"v\"} 🙂";
    const VEC2_KEY_HEX: &str = "6bcc0dc76e1df0459cb42a087e0640f165a453a4c61174e72e294937f9735c39";
    const VEC2_ENC: &str = "AGWENC1:EBESExQVFhcYGRobHB0eHyAhIiMkJSYnKCkqKzH1OMUarcwxfu6dl3iOys6WLoKQ+cjeSsc7beKht0Wr0/p92bs=";

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn kdf_matches_js_scrypt_params() {
        let k1 = derive_key(VEC1_PASS, &VEC1_SALT).expect("derive");
        assert_eq!(hex(&k1), VEC1_KEY_HEX, "N=16384,r=8,p=1,dkLen=32");
        let k2 = derive_key(VEC2_PASS, &VEC2_SALT).expect("derive");
        assert_eq!(hex(&k2), VEC2_KEY_HEX);
    }

    #[test]
    fn decrypts_vector_from_crypt_js() {
        assert_eq!(
            decrypt_text(VEC1_ENC, VEC1_PASS).expect("decrypt"),
            VEC1_PLAIN
        );
    }

    #[test]
    fn decrypts_unicode_vector_from_crypt_js() {
        assert_eq!(
            decrypt_text(VEC2_ENC, VEC2_PASS).expect("decrypt"),
            VEC2_PLAIN
        );
    }

    #[test]
    fn encrypt_reproduces_crypt_js_bytes() {
        // 同一个 salt/iv/口令，输出必须和 crypt.js 一模一样 —— 这才叫格式兼容
        let got = encrypt_text_with(VEC1_PLAIN, VEC1_PASS, &VEC1_SALT, &VEC1_IV).expect("encrypt");
        assert_eq!(got, VEC1_ENC);
    }

    #[test]
    fn encrypt_reproduces_unicode_vector() {
        let got = encrypt_text_with(VEC2_PLAIN, VEC2_PASS, &VEC2_SALT, &VEC2_IV).expect("encrypt");
        assert_eq!(got, VEC2_ENC);
    }

    #[test]
    fn roundtrip_with_random_salt_and_iv() {
        let enc = encrypt_text(VEC2_PLAIN, "p@ss word").expect("encrypt");
        assert!(is_enc_text(&enc));
        assert_eq!(
            decrypt_text(&enc, "p@ss word").expect("decrypt"),
            VEC2_PLAIN
        );
    }

    #[test]
    fn two_encryptions_of_the_same_text_differ() {
        let a = encrypt_text("same", "pass").expect("encrypt");
        let b = encrypt_text("same", "pass").expect("encrypt");
        assert_ne!(a, b, "salt/iv must be random per file");
    }

    #[test]
    fn wrong_passphrase_is_rejected() {
        let err = decrypt_text(VEC1_ENC, "wrong").expect_err("must fail");
        assert_eq!(err, CryptoError::Decrypt);
    }

    #[test]
    fn tampered_ciphertext_is_rejected() {
        let mut chars: Vec<char> = VEC1_ENC.chars().collect();
        let i = chars.len() - 3;
        chars[i] = if chars[i] == 'A' { 'B' } else { 'A' };
        let tampered: String = chars.into_iter().collect();
        assert!(
            decrypt_text(&tampered, VEC1_PASS).is_err(),
            "GCM must reject it"
        );
    }

    #[test]
    fn rejects_payloads_below_the_45_byte_floor() {
        // 头部 44 字节 + 0 字节密文：JS 那边 b.length < 45 直接拒
        let raw = vec![0u8; 44];
        let enc = format!("{}{}", MAGIC, B64.encode(&raw));
        assert_eq!(decrypt_text(&enc, "pass"), Err(CryptoError::InvalidFormat));
    }

    #[test]
    fn rejects_missing_magic_and_bad_base64() {
        assert_eq!(
            decrypt_text("hello", "pass"),
            Err(CryptoError::InvalidFormat)
        );
        assert_eq!(
            decrypt_text("AGWENC1:!!!!not-base64!!!!", "pass"),
            Err(CryptoError::InvalidFormat)
        );
        assert!(!is_enc_text("hello"));
        assert!(is_enc_text(VEC1_ENC));
    }

    #[test]
    fn encrypt_rejects_wrong_salt_or_iv_length() {
        assert_eq!(
            encrypt_text_with("x", "p", &[0u8; 15], &VEC1_IV),
            Err(CryptoError::InvalidFormat)
        );
        assert_eq!(
            encrypt_text_with("x", "p", &VEC1_SALT, &[0u8; 11]),
            Err(CryptoError::InvalidFormat)
        );
    }

    #[test]
    fn empty_plaintext_is_refused_instead_of_written_unreadable() {
        // crypt.js 会把空串加密成 44 字节，然后 decryptText 用 <45 的规则把它拒掉：
        // 写出去的文件自己也读不回来。这里在写之前就拦住。
        assert_eq!(
            encrypt_text_with("", VEC1_PASS, &VEC1_SALT, &VEC1_IV),
            Err(CryptoError::EmptyPlaintext)
        );
    }
}
