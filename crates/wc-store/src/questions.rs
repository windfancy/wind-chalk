//! 问答通道仓储（§5.5）：`ask_question` 的 pending/answered/timeout/cancelled 状态流转。

use rusqlite::{OptionalExtension, params};

use crate::{Result, SqliteStore};

/// 一条问答记录。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QuestionRow {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub tool_call_id: Option<String>,
    pub prompt_json: String,
    /// `pending` / `answered` / `timeout` / `cancelled`
    pub status: String,
    pub answer_json: Option<String>,
    pub answered_at: Option<String>,
    pub created_at: String,
    pub expires_at: String,
}

/// 新建问答记录（服务层填好 id 与过期时间）。
#[derive(Debug, Clone)]
pub struct NewQuestion {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub tool_call_id: Option<String>,
    pub prompt_json: String,
    pub expires_at: String,
}

impl SqliteStore {
    /// 插入一条 `pending` 问答。
    pub async fn insert_question(&self, input: NewQuestion) -> Result<()> {
        let created_at = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO questions(id, session_id, run_id, tool_call_id, prompt_json, status, created_at, expires_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?7)",
                    params![
                        input.id,
                        input.session_id,
                        input.run_id,
                        input.tool_call_id,
                        input.prompt_json,
                        created_at,
                        input.expires_at
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// 回答一条 `pending` 问答；返回是否命中（已结束/不存在 → false）。
    pub async fn answer_question(&self, id: &str, answer_json: &str) -> Result<bool> {
        let id = id.to_string();
        let answer_json = answer_json.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE questions SET status = 'answered', answer_json = ?2, answered_at = ?3
                     WHERE id = ?1 AND status = 'pending'",
                    params![id, answer_json, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// 把 `pending` 问答标成 `timeout` / `cancelled`；返回是否命中。
    pub async fn finish_question(&self, id: &str, status: &str) -> Result<bool> {
        let id = id.to_string();
        let status = status.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE questions SET status = ?2, answered_at = ?3
                     WHERE id = ?1 AND status = 'pending'",
                    params![id, status, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// 列 `pending` 问答（可按会话过滤），最先创建的在前面。
    pub async fn list_pending_questions(
        &self,
        session_id: Option<&str>,
    ) -> Result<Vec<QuestionRow>> {
        let session_id = session_id.map(str::to_string);
        self.db()
            .run(move |conn| {
                let mut rows = Vec::new();
                match session_id {
                    Some(session_id) => {
                        let mut statement = conn.prepare(
                            "SELECT id, session_id, run_id, tool_call_id, prompt_json, status, answer_json, answered_at, created_at, expires_at
                             FROM questions WHERE status = 'pending' AND session_id = ?1 ORDER BY created_at ASC",
                        )?;
                        let mapped = statement.query_map(params![session_id], row_to_question)?;
                        for row in mapped {
                            rows.push(row?);
                        }
                    }
                    None => {
                        let mut statement = conn.prepare(
                            "SELECT id, session_id, run_id, tool_call_id, prompt_json, status, answer_json, answered_at, created_at, expires_at
                             FROM questions WHERE status = 'pending' ORDER BY created_at ASC",
                        )?;
                        let mapped = statement.query_map([], row_to_question)?;
                        for row in mapped {
                            rows.push(row?);
                        }
                    }
                }
                Ok(rows)
            })
            .await
    }

    /// 取一条问答（测试/诊断用）。
    pub async fn get_question(&self, id: &str) -> Result<Option<QuestionRow>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT id, session_id, run_id, tool_call_id, prompt_json, status, answer_json, answered_at, created_at, expires_at
                         FROM questions WHERE id = ?1",
                        params![id],
                        row_to_question,
                    )
                    .optional()?)
            })
            .await
    }

    /// 过期的 `pending` → `timeout`，返回条数。
    pub async fn prune_expired_questions(&self, now: &str) -> Result<usize> {
        let now = now.to_string();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE questions SET status = 'timeout', answered_at = ?1
                     WHERE status = 'pending' AND expires_at <= ?1",
                    params![now],
                )?;
                Ok(changed)
            })
            .await
    }

    /// 取消某个会话/运行名下所有 `pending` 问答，返回条数。
    pub async fn cancel_pending_questions(&self, session_id: &str) -> Result<usize> {
        let session_id = session_id.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE questions SET status = 'cancelled', answered_at = ?2
                     WHERE status = 'pending' AND session_id = ?1",
                    params![session_id, now],
                )?;
                Ok(changed)
            })
            .await
    }
}

fn row_to_question(row: &rusqlite::Row<'_>) -> rusqlite::Result<QuestionRow> {
    Ok(QuestionRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        run_id: row.get(2)?,
        tool_call_id: row.get(3)?,
        prompt_json: row.get(4)?,
        status: row.get(5)?,
        answer_json: row.get(6)?,
        answered_at: row.get(7)?,
        created_at: row.get(8)?,
        expires_at: row.get(9)?,
    })
}
