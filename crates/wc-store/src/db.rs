//! SQLite 连接与异步桥接。
//!
//! `rusqlite` 是阻塞 API：所有访问走 [`std::sync::Mutex`] + `spawn_blocking`，
//! 事务内**不得** `await`（§3.2 实现约束）。

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::Connection;

use crate::{Result, StoreError};

/// 打开时的 PRAGMA 组合：WAL + NORMAL 同步 + 5s 忙等 + 外键。
const PRAGMAS: &str = "PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;";

/// 忙等超时（毫秒）。
pub const BUSY_TIMEOUT_MS: u64 = 5_000;

/// 数据库句柄（可克隆，克隆共享同一连接）。
#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    /// 打开（或创建）数据库文件并应用 PRAGMA。
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::configure(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// 内存库（测试用）。
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::configure(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn configure(conn: &Connection) -> Result<()> {
        // `journal_mode` 会返回一行结果，必须用 query_row；WAL 对内存库自动退化为 memory。
        let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        conn.execute_batch(PRAGMAS)?;
        conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
        Ok(())
    }

    /// 在阻塞线程池里独占执行一段数据库操作。
    ///
    /// 闭包拿到 `&mut Connection`，因此可以在里面开事务；**不要在闭包里做 IO 或 await**。
    pub async fn run<F, T>(&self, action: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            // 连接锁被前一次 panic 毒化时自动恢复（不永久挂库）。
            let mut guard = match conn.lock() {
                Ok(guard) => guard,
                Err(poisoned) => {
                    tracing::warn!("数据库连接锁曾被 panic 毒化，已恢复继续使用");
                    conn.clear_poison();
                    poisoned.into_inner()
                }
            };
            run_guarded(&mut guard, action)
        })
        .await
        .map_err(|error| StoreError::Sqlite(format!("阻塞任务失败: {error}")))?
    }

    /// 把当前数据库一致性快照写到 `target`（SQLite `VACUUM INTO`，含 WAL 已提交内容；目标必须不存在）。
    pub async fn vacuum_into(&self, target: &str) -> Result<()> {
        let target = target.to_string();
        self.run(move |conn| {
            conn.execute("VACUUM INTO ?1", rusqlite::params![target])?;
            Ok(())
        })
        .await
    }

    /// 同步执行（启动期/子命令等非 async 上下文用）。
    pub fn run_sync<F, T>(&self, action: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T>,
    {
        let mut guard = match self.conn.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                tracing::warn!("数据库连接锁曾被 panic 毒化，已恢复继续使用");
                self.conn.clear_poison();
                poisoned.into_inner()
            }
        };
        run_guarded(&mut guard, action)
    }
}

/// 执行闭包并隔离 panic：闭包 panic 时回滚未提交事务并转成 `StoreError`，
/// 避免一次 panic 永久毒化全局连接。
fn run_guarded<F, T>(conn: &mut Connection, action: F) -> Result<T>
where
    F: FnOnce(&mut Connection) -> Result<T>,
{
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| action(conn))) {
        Ok(result) => result,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|text| (*text).to_string()))
                .unwrap_or_else(|| "未知 panic".to_string());
            let _ = conn.execute_batch("ROLLBACK");
            tracing::error!(panic = %detail, "数据库操作闭包 panic 已隔离并回滚");
            Err(StoreError::Sqlite(format!("数据库操作异常终止: {detail}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pragmas_are_applied() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        db.run_sync(|conn| {
            let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
            assert_eq!(mode.to_ascii_lowercase(), "wal");
            let foreign: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
            assert_eq!(foreign, 1);
            Ok(())
        })
        .unwrap();
    }

    #[tokio::test]
    async fn run_executes_on_blocking_pool() {
        let db = Db::open_in_memory().unwrap();
        db.run(|conn| {
            conn.execute_batch("CREATE TABLE t(x INTEGER)")?;
            conn.execute("INSERT INTO t(x) VALUES (7)", [])?;
            let value: i64 = conn.query_row("SELECT x FROM t", [], |row| row.get(0))?;
            assert_eq!(value, 7);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn concurrent_writers_do_not_fail_with_busy() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        db.run(|conn| {
            conn.execute_batch("CREATE TABLE t(x INTEGER)")?;
            Ok(())
        })
        .await
        .unwrap();

        let mut tasks = Vec::new();
        for index in 0..16 {
            let db = db.clone();
            tasks.push(tokio::spawn(async move {
                db.run(move |conn| {
                    conn.execute("INSERT INTO t(x) VALUES (?1)", [index])?;
                    Ok(())
                })
                .await
            }));
        }
        for task in tasks {
            task.await.unwrap().expect("并发写不应 BUSY 失败");
        }
        let count: i64 = db
            .run(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM t", [], |row| row.get(0))?))
            .await
            .unwrap();
        assert_eq!(count, 16);
    }
}
