//! CatPaw 原生协议加密/解密模块
//!
//! 对标 catpawai-proxy clean/catpaw-crypto.js
//!
//! CatPaw 后端在认证模式下要求请求体加密、响应体解密：
//! 1. 从 CatPawAI 扩展的 extension.js 中提取 XOR 加密的 RSA 密钥对
//! 2. 每次请求生成随机 16 字节 AES 密钥
//! 3. 用 RSA-OAEP(SHA1) 加密 AES 密钥，放入 `encrypted-key` 请求头
//! 4. 用 AES-128-ECB 加密 JSON 请求体
//! 5. 响应体同样用 AES-128-ECB 加密，密钥在 `encrypted-key` 响应头

use aes::Aes128;
use base64::{engine::general_purpose, Engine};
use cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyInit};
use ecb::{Decryptor, Encryptor};
use rand::RngCore;
use rsa::pkcs8::{DecodePrivateKey, DecodePublicKey};
use rsa::{Oaep, RsaPrivateKey, RsaPublicKey};
use sha1::Sha1;
use std::path::{Path, PathBuf};
use tracing::{debug, warn};

/// XOR 解密密钥（与 CatPawAI 扩展中的硬编码值一致）
const XOR_KEY: &str = "ThisIsMyXorKey";

/// Windows 默认扩展路径
const WINDOWS_EXTENSION_JS: &str =
    "D:\\Programs\\CatPawAI\\resources\\app\\extensions\\mt-idekit.mt-idekit-code\\out\\extension.js";

/// CatPaw 加密客户端
pub struct CatpawCrypto {
    public_key: RsaPublicKey,
    private_key: RsaPrivateKey,
}

/// 从 extension.js 提取的密钥对
struct KeyPair {
    public_key_pem: String,
    private_key_pem: String,
}

/// XOR 解密
///
/// 对标 catpaw-crypto.js xorDecipher()
fn xor_decipher(encoded: &str, key: &str) -> String {
    if encoded.is_empty() || key.is_empty() {
        return String::new();
    }

    let input = match general_purpose::STANDARD.decode(encoded) {
        Ok(bytes) => bytes,
        Err(_) => return String::new(),
    };

    let key_bytes = key.as_bytes();
    let mut output = Vec::with_capacity(input.len());

    for (i, &byte) in input.iter().enumerate() {
        output.push(byte ^ key_bytes[i % key_bytes.len()]);
    }

    String::from_utf8_lossy(&output).into_owned()
}

/// 从 extension.js 文件中读取 RSA 密钥对
///
/// 对标 catpaw-crypto.js readKeyPairFromExtension()
/// 在 extension.js 中查找 `this.key1=this.xorDecipher("...",this.xorKey)` 模式
fn read_key_pair_from_extension(extension_path: &Path) -> anyhow::Result<KeyPair> {
    let source = std::fs::read_to_string(extension_path).map_err(|e| {
        anyhow::anyhow!(
            "Failed to read CatPawAI extension.js at {}: {}",
            extension_path.display(),
            e
        )
    })?;

    // 使用正则匹配 key1 和 key2 的 XOR 加密值
    let re = regex::Regex::new(r#"this\.key([12])=this\.xorDecipher\("([^"]+)",this\.xorKey\)"#)
        .map_err(|e| anyhow::anyhow!("Failed to compile regex: {}", e))?;

    let mut key1_encoded = String::new();
    let mut key2_encoded = String::new();

    for cap in re.captures_iter(&source) {
        match &cap[1] {
            "1" => key1_encoded = cap[2].to_string(),
            "2" => key2_encoded = cap[2].to_string(),
            _ => {}
        }
    }

    if key1_encoded.is_empty() || key2_encoded.is_empty() {
        anyhow::bail!(
            "CatPawAI encryption keys were not found in extension.js. \
             Looked for this.key1 and this.key2 xorDecipher patterns."
        );
    }

    let public_key_pem = xor_decipher(&key1_encoded, XOR_KEY);
    let private_key_pem = xor_decipher(&key2_encoded, XOR_KEY);

    if !public_key_pem.contains("BEGIN PUBLIC KEY") {
        anyhow::bail!("Decrypted public key is invalid (no PEM header found)");
    }
    if !private_key_pem.contains("BEGIN PRIVATE KEY") {
        anyhow::bail!("Decrypted private key is invalid (no PEM header found)");
    }

    debug!("CatPawAI encryption keys extracted successfully");

    Ok(KeyPair {
        public_key_pem,
        private_key_pem,
    })
}

/// 解析默认扩展路径
fn resolve_default_extension_path() -> PathBuf {
    PathBuf::from(WINDOWS_EXTENSION_JS)
}

impl CatpawCrypto {
    /// 从 CatPawAI 扩展创建加密客户端
    pub fn from_extension() -> anyhow::Result<Self> {
        let extension_path = resolve_default_extension_path();
        Self::from_extension_path(&extension_path)
    }

    /// 从指定路径的 extension.js 创建加密客户端
    pub fn from_extension_path(extension_path: &Path) -> anyhow::Result<Self> {
        let key_pair = read_key_pair_from_extension(extension_path)?;

        let public_key = RsaPublicKey::from_public_key_pem(&key_pair.public_key_pem)
            .map_err(|e| anyhow::anyhow!("Failed to load RSA public key: {}", e))?;

        let private_key = RsaPrivateKey::from_pkcs8_pem(&key_pair.private_key_pem)
            .map_err(|e| anyhow::anyhow!("Failed to load RSA private key: {}", e))?;

        Ok(Self {
            public_key,
            private_key,
        })
    }

    /// 生成随机 16 字节 AES 密钥
    fn generate_aes_key() -> [u8; 16] {
        let mut key = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut key);
        key
    }

    /// 用 RSA-OAEP(SHA1) 加密 AES 密钥
    ///
    /// 对标 catpaw-crypto.js encryptAesKey()
    /// 注意：AES 密钥先 base64 编码，再用 RSA 加密
    fn encrypt_aes_key(&self, aes_key: &[u8; 16]) -> anyhow::Result<String> {
        // 先将 AES 密钥 base64 编码
        let encoded_aes_key = general_purpose::STANDARD.encode(aes_key);

        let padding = Oaep::new::<Sha1>();
        let encrypted = self
            .public_key
            .encrypt(&mut rand::thread_rng(), padding, encoded_aes_key.as_bytes())
            .map_err(|e| anyhow::anyhow!("RSA encryption failed: {}", e))?;

        Ok(general_purpose::STANDARD.encode(encrypted))
    }

    /// 用 RSA-OAEP(SHA1) 解密 AES 密钥
    ///
    /// 对标 catpaw-crypto.js decryptAesKey()
    fn decrypt_aes_key(&self, encrypted_key: &str) -> anyhow::Result<[u8; 16]> {
        let encrypted = general_purpose::STANDARD
            .decode(encrypted_key)
            .map_err(|e| anyhow::anyhow!("Failed to decode encrypted key base64: {}", e))?;

        let padding = Oaep::new::<Sha1>();
        let decrypted = self
            .private_key
            .decrypt(padding, &encrypted)
            .map_err(|e| anyhow::anyhow!("RSA decryption failed: {}", e))?;

        // 解密后得到 base64 编码的 AES 密钥
        let encoded_aes_key = String::from_utf8(decrypted)
            .map_err(|e| anyhow::anyhow!("Failed to convert decrypted key to string: {}", e))?;

        let aes_key_bytes = general_purpose::STANDARD
            .decode(encoded_aes_key.trim())
            .map_err(|e| anyhow::anyhow!("Failed to decode AES key base64: {}", e))?;

        if aes_key_bytes.len() != 16 {
            anyhow::bail!(
                "Decrypted AES key has wrong length: expected 16, got {}",
                aes_key_bytes.len()
            );
        }

        let mut key = [0u8; 16];
        key.copy_from_slice(&aes_key_bytes);
        Ok(key)
    }

    /// 用 AES-128-ECB 加密数据
    ///
    /// 对标 catpaw-crypto.js encryptWithAes()
    fn encrypt_with_aes(&self, plaintext: &str, aes_key: &[u8; 16]) -> anyhow::Result<String> {
        let cipher = Encryptor::<Aes128>::new(aes_key.into());
        let plaintext_bytes = plaintext.as_bytes();
        let buf_len = ((plaintext_bytes.len() / 16) + 1) * 16;
        let mut buf = vec![0u8; buf_len];
        buf[..plaintext_bytes.len()].copy_from_slice(plaintext_bytes);
        let encrypted = cipher
            .encrypt_padded_mut::<Pkcs7>(&mut buf, plaintext_bytes.len())
            .map_err(|e| anyhow::anyhow!("AES encryption failed: {}", e))?;
        Ok(general_purpose::STANDARD.encode(encrypted))
    }

    /// 用 AES-128-ECB 解密数据
    ///
    /// 对标 catpaw-crypto.js decryptWithAes()
    fn decrypt_with_aes(&self, ciphertext: &str, aes_key: &[u8; 16]) -> anyhow::Result<String> {
        let mut ciphertext_bytes = general_purpose::STANDARD
            .decode(ciphertext)
            .map_err(|e| anyhow::anyhow!("Failed to decode AES ciphertext base64: {}", e))?;

        let cipher = Decryptor::<Aes128>::new(aes_key.into());
        let decrypted = cipher
            .decrypt_padded_mut::<Pkcs7>(&mut ciphertext_bytes)
            .map_err(|e| anyhow::anyhow!("AES decryption failed: {}", e))?;

        String::from_utf8(decrypted.to_vec())
            .map_err(|e| anyhow::anyhow!("Failed to convert decrypted data to UTF-8: {}", e))
    }

    /// 加密请求
    ///
    /// 对标 catpaw-crypto.js encryptRequest()
    /// 返回 (encrypted_body, encrypted_key_header)
    pub fn encrypt_request(&self, payload: &str) -> anyhow::Result<(String, String)> {
        let aes_key = Self::generate_aes_key();
        let encrypted_body = self.encrypt_with_aes(payload, &aes_key)?;
        let encrypted_key = self.encrypt_aes_key(&aes_key)?;
        Ok((encrypted_body, encrypted_key))
    }

    /// 解密响应
    ///
    /// 对标 catpaw-crypto.js decryptResponse()
    pub fn decrypt_response(&self, payload: &str, encrypted_key: &str) -> anyhow::Result<String> {
        if encrypted_key.is_empty() || payload.is_empty() {
            return Ok(payload.to_string());
        }

        let aes_key = self.decrypt_aes_key(encrypted_key)?;
        let decrypted = self.decrypt_with_aes(payload, &aes_key)?;

        // 尝试解析为 JSON 再重新序列化（与 JS 行为一致）
        match serde_json::from_str::<serde_json::Value>(&decrypted) {
            Ok(v) => Ok(serde_json::to_string(&v).unwrap_or(decrypted)),
            Err(_) => Ok(decrypted),
        }
    }
}

/// 判断是否需要加密
///
/// 对标 catpaw-crypto.js shouldEncryptCatPawTraffic()
pub fn should_encrypt(auth_mode: &str, has_token: bool) -> bool {
    // 检查环境变量 CATPAWAI_ENCRYPTION
    if let Ok(value) = std::env::var("CATPAWAI_ENCRYPTION") {
        let lower = value.to_lowercase();
        if lower == "0" || lower == "false" || lower == "off" {
            return false;
        }
        if lower == "1" || lower == "true" || lower == "on" {
            return true;
        }
    }

    // auto 模式：CatPaw 认证模式时启用加密
    auth_mode.eq_ignore_ascii_case("catpaw") || has_token
}

/// 全局加密客户端（惰性初始化）
static CRYPTO_INSTANCE: once_cell::sync::OnceCell<Option<CatpawCrypto>> = once_cell::sync::OnceCell::new();

/// 获取全局加密客户端
pub fn get_crypto() -> Option<&'static CatpawCrypto> {
    CRYPTO_INSTANCE
        .get_or_init(|| {
            match CatpawCrypto::from_extension() {
                Ok(crypto) => {
                    debug!("CatPaw crypto client initialized");
                    Some(crypto)
                }
                Err(e) => {
                    warn!("Failed to initialize CatPaw crypto: {}", e);
                    None
                }
            }
        })
        .as_ref()
}
