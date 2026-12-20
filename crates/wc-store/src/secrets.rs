//! 密钥静态加密（§4.1 / §9.3）：AES-256-GCM，密文布局 `nonce(12) || ciphertext||tag`。
//!
//! 主密钥来自 `keys/secret.key`（[`crate::secret`]）。解密失败一律 `E_KEY_MISMATCH`，
//! 不静默重生、不返回空串。

use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit, OsRng};
use aes_gcm::{AeadCore, Aes256Gcm, Key, Nonce};

use crate::{Result, StoreError};

/// Nonce 长度（GCM 标准 96 位）。
pub const NONCE_LEN: usize = 12;

/// 一把主密钥对应的加解密器（可克隆；克隆共享同一密钥）。
#[derive(Clone)]
pub struct SecretBox {
    cipher: Aes256Gcm,
}

impl SecretBox {
    /// 由 32 字节主密钥构造。
    pub fn new(key: &[u8; 32]) -> Self {
        let key = Key::<Aes256Gcm>::from_slice(key);
        Self {
            cipher: Aes256Gcm::new(key),
        }
    }

    /// 从密钥文件加载（文件必须存在且正好 32 字节）。
    pub fn from_key_file(path: &Path) -> Result<Self> {
        let key = crate::secret::read_secret_key(path)?;
        Ok(Self::new(&key))
    }

    /// 加密一段文本；每次调用随机 nonce，所以同一明文两次密文不同。
    pub fn encrypt(&self, plaintext: &str) -> Result<Vec<u8>> {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let ciphertext = self
            .cipher
            .encrypt(&nonce, plaintext.as_bytes())
            .map_err(|_| StoreError::KeyMismatch("加密失败".to_string()))?;
        let mut blob = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        blob.extend_from_slice(nonce.as_slice());
        blob.extend_from_slice(&ciphertext);
        Ok(blob)
    }

    /// 解密；长度不足、篡改或密钥不匹配都会失败。
    pub fn decrypt(&self, blob: &[u8]) -> Result<String> {
        if blob.len() <= NONCE_LEN {
            return Err(StoreError::KeyMismatch("密文长度不足".to_string()));
        }
        let (nonce_bytes, ciphertext) = blob.split_at(NONCE_LEN);
        let nonce = Nonce::from_slice(nonce_bytes);
        let plaintext = self.cipher.decrypt(nonce, ciphertext).map_err(|_| {
            StoreError::KeyMismatch("解密失败（密钥不匹配或密文被改动）".to_string())
        })?;
        String::from_utf8(plaintext)
            .map_err(|_| StoreError::KeyMismatch("解密结果不是 UTF-8".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret_box(seed: u8) -> SecretBox {
        SecretBox::new(&[seed; 32])
    }

    #[test]
    fn encrypt_then_decrypt_round_trips() {
        let box_ = secret_box(7);
        let blob = box_.encrypt("sk-test-123456").unwrap();
        assert!(blob.len() > NONCE_LEN);
        assert_ne!(&blob[..], b"sk-test-123456");
        assert_eq!(box_.decrypt(&blob).unwrap(), "sk-test-123456");
    }

    #[test]
    fn same_plaintext_gets_different_ciphertexts() {
        let box_ = secret_box(7);
        let a = box_.encrypt("same").unwrap();
        let b = box_.encrypt("same").unwrap();
        assert_ne!(a, b, "nonce 必须每次随机");
        assert_eq!(box_.decrypt(&a).unwrap(), "same");
        assert_eq!(box_.decrypt(&b).unwrap(), "same");
    }

    #[test]
    fn wrong_key_fails_loudly() {
        let blob = secret_box(1).encrypt("secret").unwrap();
        let error = secret_box(2).decrypt(&blob).unwrap_err();
        assert!(matches!(error, StoreError::KeyMismatch(_)), "{error}");
        assert_eq!(error.code(), wc_core::ErrorCode::KeyMismatch);
    }

    #[test]
    fn tampered_ciphertext_fails() {
        let box_ = secret_box(3);
        let mut blob = box_.encrypt("secret").unwrap();
        let last = blob.len() - 1;
        blob[last] ^= 0x01;
        assert!(box_.decrypt(&blob).is_err());
    }

    #[test]
    fn truncated_blob_fails() {
        let box_ = secret_box(3);
        assert!(box_.decrypt(&[]).is_err());
        assert!(box_.decrypt(b"short").is_err());
        let blob = box_.encrypt("x").unwrap();
        assert!(box_.decrypt(&blob[..NONCE_LEN]).is_err());
    }

    #[test]
    fn loads_key_from_file_and_matches_in_memory_construction() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("secret.key");
        let key = crate::secret::ensure_secret_key(&key_path).unwrap();
        let from_file = SecretBox::from_key_file(&key_path).unwrap();
        let blob = from_file.encrypt("hello").unwrap();
        assert_eq!(SecretBox::new(&key).decrypt(&blob).unwrap(), "hello");
    }
}
