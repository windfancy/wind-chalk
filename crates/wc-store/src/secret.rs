//! 主密钥（`keys/secret.key`）：32 字节随机，用于 AES-256-GCM 加密 API key / MCP env。
//!
//! 纪律（§9.3）：文件存在但读不出 32 字节 → `E_KEY_MISMATCH`，**不静默重生**。

use std::path::Path;

use crate::{Result, StoreError};

/// 主密钥长度（AES-256）。
pub const SECRET_KEY_LEN: usize = 32;

/// 读取主密钥；不存在则生成并落盘（Unix 0600）。
pub fn ensure_secret_key(path: &Path) -> Result<[u8; SECRET_KEY_LEN]> {
    if path.exists() {
        return read_secret_key(path);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut key = [0u8; SECRET_KEY_LEN];
    getrandom::getrandom(&mut key).map_err(|error| {
        StoreError::KeyMismatch(format!("系统熵源不可用，无法生成主密钥: {error}"))
    })?;
    write_private(path, &key)?;
    tracing::info!(path = %path.display(), "已生成新的主密钥（0600）");
    Ok(key)
}

/// 读取已存在的主密钥（长度不对即视为损坏）。
pub fn read_secret_key(path: &Path) -> Result<[u8; SECRET_KEY_LEN]> {
    let bytes = std::fs::read(path)
        .map_err(|error| StoreError::KeyMismatch(format!("{}: {error}", path.display())))?;
    if bytes.len() != SECRET_KEY_LEN {
        return Err(StoreError::KeyMismatch(format!(
            "{}: 期望 {SECRET_KEY_LEN} 字节，实际 {} 字节",
            path.display(),
            bytes.len()
        )));
    }
    let mut key = [0u8; SECRET_KEY_LEN];
    key.copy_from_slice(&bytes);
    Ok(key)
}

/// 以私有权限写文件（Unix 0600；Windows 依赖用户目录 ACL）。
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)?;
    restrict_permissions(path)?;
    Ok(())
}

/// 收紧文件权限（Unix 0600；其他平台 no-op）。
pub fn restrict_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_mode(0o600);
        std::fs::set_permissions(path, permissions)?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_then_reads_same_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys").join("secret.key");
        let first = ensure_secret_key(&path).unwrap();
        let second = ensure_secret_key(&path).unwrap();
        assert_eq!(first, second, "第二次必须读回同一把密钥");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 32);
    }

    #[test]
    fn truncated_key_file_is_rejected_not_regenerated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.key");
        std::fs::write(&path, b"too-short").unwrap();
        let error = ensure_secret_key(&path).unwrap_err();
        assert!(matches!(error, StoreError::KeyMismatch(_)), "{error}");
        // 关键：没有静默覆盖
        assert_eq!(std::fs::read(&path).unwrap(), b"too-short");
    }

    #[test]
    fn missing_key_file_is_reported_without_creating() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nope.key");
        assert!(read_secret_key(&path).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn distinct_homes_get_distinct_keys() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let key_a = ensure_secret_key(&a.path().join("k")).unwrap();
        let key_b = ensure_secret_key(&b.path().join("k")).unwrap();
        assert_ne!(key_a, key_b);
    }
}
