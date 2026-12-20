//! 单实例锁（§6.2）：同一 `data/` 只允许一个进程持有。
//!
//! 用操作系统的文件锁（进程退出自动释放，不留陈旧锁）；拿不到锁即 `E_LOCKED`。

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::{Result, StoreError};

/// 持有中的实例锁；drop 时释放。
#[derive(Debug)]
pub struct InstanceLock {
    file: File,
    path: PathBuf,
}

impl InstanceLock {
    /// 尝试获取锁。已占用返回 `StoreError::Locked`。
    pub fn acquire(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;

        match file.try_lock() {
            Ok(()) => {}
            Err(_) => {
                return Err(StoreError::Locked(format!(
                    "{} 已被另一个 wind-chalk 进程持有",
                    path.display()
                )));
            }
        }

        // 写入持有者信息，便于人工排查（不参与锁语义）。
        let _ = file.set_len(0);
        let _ = file.write_all(format!("pid={}\n", std::process::id()).as_bytes());
        let _ = file.flush();

        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    /// 锁文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // 显式释放（drop 后 file 也会关，但显式 unlock 语义更清楚）。
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_is_refused_until_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locks").join("wind-chalk.lock");

        let first = InstanceLock::acquire(&path).expect("第一把锁应成功");
        let error = InstanceLock::acquire(&path).expect_err("同一进程第二次拿锁也必须失败");
        assert!(matches!(error, StoreError::Locked(_)), "{error}");
        assert_eq!(error.code(), wc_core::ErrorCode::Locked);

        drop(first);
        let second = InstanceLock::acquire(&path).expect("释放后应可重新获取");
        drop(second);
    }

    #[test]
    fn lock_writes_pid_for_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wind-chalk.lock");
        let lock = InstanceLock::acquire(&path).unwrap();
        assert_eq!(lock.path(), path.as_path());
        // Windows 上文件锁是强制的：持有期间连自己都读不到内容，先释放再读。
        drop(lock);
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.contains(&format!("pid={}", std::process::id())),
            "{content}"
        );
    }
}
