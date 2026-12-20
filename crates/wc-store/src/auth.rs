//! 本地账户与 Web 会话（M4，§9.1）。
//!
//! 只在「非回环绑定」或 `auth = required` 时用到：口令哈希是 Argon2id（PHC 字符串），
//! Web 会话只存 `sha256(token)` 与过期时间（RFC3339 UTC 毫秒文本）。

use rusqlite::{OptionalExtension, params};

use crate::{Result, SqliteStore};

/// 账户记录（含口令哈希，仅服务端内部用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRecord {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
}

/// 已登录会话对应的用户（不含任何口令材料）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionUser {
    pub user_id: i64,
    pub username: String,
}

impl SqliteStore {
    /// 账户数量（判断是否需要首次 setup）。
    pub async fn user_count(&self) -> Result<i64> {
        self.db()
            .run(|conn| {
                let count: i64 =
                    conn.query_row("SELECT COUNT(*) FROM users", [], |row| row.get(0))?;
                Ok(count)
            })
            .await
    }

    /// 按用户名查账户。
    pub async fn find_user(&self, username: &str) -> Result<Option<UserRecord>> {
        let username = username.to_string();
        self.db()
            .run(move |conn| {
                let record = conn
                    .query_row(
                        "SELECT id, username, password_hash FROM users WHERE username = ?1",
                        params![username],
                        |row| {
                            Ok(UserRecord {
                                id: row.get(0)?,
                                username: row.get(1)?,
                                password_hash: row.get(2)?,
                            })
                        },
                    )
                    .optional()?;
                Ok(record)
            })
            .await
    }

    /// 建账户（口令哈希由调用方用 Argon2id 生成）。
    pub async fn create_user(&self, username: &str, password_hash: &str) -> Result<i64> {
        let username = username.to_string();
        let password_hash = password_hash.to_string();
        let created_at = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO users(username, password_hash, created_at) VALUES (?1, ?2, ?3)",
                    params![username, password_hash, created_at],
                )?;
                Ok(conn.last_insert_rowid())
            })
            .await
    }

    /// 写入一条 Web 会话（参数是 token 的 sha256 十六进制）。
    pub async fn create_web_session(
        &self,
        token_hash: &str,
        user_id: i64,
        expires_at: &str,
    ) -> Result<()> {
        let token_hash = token_hash.to_string();
        let expires_at = expires_at.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO web_sessions(token_hash, user_id, created_at, expires_at, last_seen_at)
                     VALUES (?1, ?2, ?3, ?4, ?3)",
                    params![token_hash, user_id, now, expires_at],
                )?;
                Ok(())
            })
            .await
    }

    /// 用 token 哈希查有效会话（顺带刷新 `last_seen_at`；过期或不存在返回 `None`）。
    pub async fn web_session_user(
        &self,
        token_hash: &str,
        now: &str,
    ) -> Result<Option<SessionUser>> {
        let token_hash = token_hash.to_string();
        let now = now.to_string();
        self.db()
            .run(move |conn| {
                let found = conn
                    .query_row(
                        "SELECT s.user_id, u.username, s.expires_at
                         FROM web_sessions s JOIN users u ON u.id = s.user_id
                         WHERE s.token_hash = ?1",
                        params![token_hash],
                        |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                            ))
                        },
                    )
                    .optional()?;
                let Some((user_id, username, expires_at)) = found else {
                    return Ok(None);
                };
                // RFC3339 文本按字典序比较即可（同格式 UTC 毫秒）
                if expires_at.as_str() <= now.as_str() {
                    conn.execute(
                        "DELETE FROM web_sessions WHERE token_hash = ?1",
                        params![token_hash],
                    )?;
                    return Ok(None);
                }
                conn.execute(
                    "UPDATE web_sessions SET last_seen_at = ?1 WHERE token_hash = ?2",
                    params![now, token_hash],
                )?;
                Ok(Some(SessionUser { user_id, username }))
            })
            .await
    }

    /// 删除一条 Web 会话（登出）。
    pub async fn delete_web_session(&self, token_hash: &str) -> Result<()> {
        let token_hash = token_hash.to_string();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "DELETE FROM web_sessions WHERE token_hash = ?1",
                    params![token_hash],
                )?;
                Ok(())
            })
            .await
    }

    /// 清理过期会话，返回删除条数。
    pub async fn purge_expired_web_sessions(&self, now: &str) -> Result<usize> {
        let now = now.to_string();
        self.db()
            .run(move |conn| {
                let removed = conn.execute(
                    "DELETE FROM web_sessions WHERE expires_at <= ?1",
                    params![now],
                )?;
                Ok(removed)
            })
            .await
    }

    /// 改口令（重新写入 Argon2id 哈希）。
    pub async fn update_user_password(&self, username: &str, password_hash: &str) -> Result<bool> {
        let username = username.to_string();
        let password_hash = password_hash.to_string();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE users SET password_hash = ?2 WHERE username = ?1",
                    params![username, password_hash],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// 删掉某个用户的全部 Web 会话（改口令/强制重新登录用）。
    pub async fn delete_user_web_sessions(&self, user_id: i64) -> Result<usize> {
        self.db()
            .run(move |conn| {
                let removed = conn.execute(
                    "DELETE FROM web_sessions WHERE user_id = ?1",
                    params![user_id],
                )?;
                Ok(removed)
            })
            .await
    }
}
