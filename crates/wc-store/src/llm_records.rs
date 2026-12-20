//! LLM 请求记录（`llm_records`）：用于审计/排查每个角色每次模型调用。

use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};

use crate::{Result, SqliteStore};

/// 列表用的摘要行（不包含完整 request/response 大字段）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LlmRecordSummary {
    pub id: i64,
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub subagent_id: Option<String>,
    pub role: String,
    pub profile: Option<String>,
    pub model: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub duration_ms: i64,
    pub status: String,
    pub error: Option<String>,
    pub response_preview: Option<String>,
    pub created_at: String,
}

/// 完整记录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LlmRecordRow {
    pub id: i64,
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub subagent_id: Option<String>,
    pub role: String,
    pub profile: Option<String>,
    pub model: Option<String>,
    pub request_json: String,
    pub response_text: Option<String>,
    pub tool_calls_json: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub duration_ms: i64,
    pub status: String,
    pub error: Option<String>,
    pub created_at: String,
}

/// 新建记录输入。
#[derive(Debug, Clone)]
pub struct NewLlmRecord {
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub subagent_id: Option<String>,
    pub role: String,
    pub profile: Option<String>,
    pub model: Option<String>,
    pub request_json: String,
    pub response_text: Option<String>,
    pub tool_calls_json: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub duration_ms: i64,
    pub status: String,
    pub error: Option<String>,
}

/// 查询过滤。
#[derive(Debug, Clone, Default)]
pub struct LlmRecordFilter {
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub role: Option<String>,
    pub limit: usize,
}

fn row_to_summary(row: &Row<'_>) -> rusqlite::Result<LlmRecordSummary> {
    Ok(LlmRecordSummary {
        id: row.get(0)?,
        session_id: row.get(1)?,
        run_id: row.get(2)?,
        subagent_id: row.get(3)?,
        role: row.get(4)?,
        profile: row.get(5)?,
        model: row.get(6)?,
        input_tokens: row.get(7)?,
        output_tokens: row.get(8)?,
        duration_ms: row.get(9)?,
        status: row.get(10)?,
        error: row.get(11)?,
        response_preview: row.get(12)?,
        created_at: row.get(13)?,
    })
}

fn row_to_full(row: &Row<'_>) -> rusqlite::Result<LlmRecordRow> {
    Ok(LlmRecordRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        run_id: row.get(2)?,
        subagent_id: row.get(3)?,
        role: row.get(4)?,
        profile: row.get(5)?,
        model: row.get(6)?,
        request_json: row.get(7)?,
        response_text: row.get(8)?,
        tool_calls_json: row.get(9)?,
        input_tokens: row.get(10)?,
        output_tokens: row.get(11)?,
        duration_ms: row.get(12)?,
        status: row.get(13)?,
        error: row.get(14)?,
        created_at: row.get(15)?,
    })
}

impl SqliteStore {
    /// 写入一条 LLM 请求记录，并在超过保留上限时裁剪旧记录。
    pub async fn insert_llm_record(&self, input: NewLlmRecord, keep_rows: usize) -> Result<i64> {
        let now = wc_core::clock::now_rfc3339();
        let keep = keep_rows.max(1) as i64;
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO llm_records (session_id, run_id, subagent_id, role, profile, model, request_json, response_text, tool_calls_json, input_tokens, output_tokens, duration_ms, status, error, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                    params![
                        input.session_id,
                        input.run_id,
                        input.subagent_id,
                        input.role,
                        input.profile,
                        input.model,
                        input.request_json,
                        input.response_text,
                        input.tool_calls_json,
                        input.input_tokens,
                        input.output_tokens,
                        input.duration_ms,
                        input.status,
                        input.error,
                        now,
                    ],
                )?;
                let id = conn.last_insert_rowid();
                conn.execute(
                    "DELETE FROM llm_records WHERE id NOT IN (
                        SELECT id FROM llm_records ORDER BY id DESC LIMIT ?1
                     )",
                    params![keep],
                )?;
                Ok(id)
            })
            .await
    }

    pub async fn list_llm_records(&self, filter: LlmRecordFilter) -> Result<Vec<LlmRecordSummary>> {
        let limit = filter.limit.clamp(1, 500) as i64;
        self.db()
            .run(move |conn| {
                let mut sql = String::from(
                    "SELECT id, session_id, run_id, subagent_id, role, profile, model, input_tokens, output_tokens, duration_ms, status, error, substr(COALESCE(response_text, ''), 1, 200), created_at FROM llm_records WHERE 1=1",
                );
                let mut values: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(session_id) = filter.session_id.filter(|value| !value.trim().is_empty()) {
                    values.push(rusqlite::types::Value::Text(session_id));
                    sql.push_str(&format!(" AND session_id = ?{}", values.len()));
                }
                if let Some(run_id) = filter.run_id.filter(|value| !value.trim().is_empty()) {
                    values.push(rusqlite::types::Value::Text(run_id));
                    sql.push_str(&format!(" AND run_id = ?{}", values.len()));
                }
                if let Some(role) = filter.role.filter(|value| !value.trim().is_empty()) {
                    values.push(rusqlite::types::Value::Text(role));
                    sql.push_str(&format!(" AND role = ?{}", values.len()));
                }
                values.push(rusqlite::types::Value::Integer(limit));
                sql.push_str(&format!(" ORDER BY id DESC LIMIT ?{}", values.len()));
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(values), row_to_summary)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
    }

    pub async fn get_llm_record(&self, id: i64) -> Result<Option<LlmRecordRow>> {
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, run_id, subagent_id, role, profile, model, request_json, response_text, tool_calls_json, input_tokens, output_tokens, duration_ms, status, error, created_at FROM llm_records WHERE id = ?1",
                )?;
                let mut rows = stmt.query_map(params![id], row_to_full)?;
                Ok(rows.next().transpose()?)
            })
            .await
    }

    /// 清空记录（可按 session_id 过滤；None = 清空全部）。
    pub async fn delete_llm_records(&self, session_id: Option<&str>) -> Result<usize> {
        let session_id = session_id.map(str::to_string);
        self.db()
            .run(move |conn| {
                let changed = match session_id {
                    Some(session_id) => conn.execute(
                        "DELETE FROM llm_records WHERE session_id = ?1",
                        params![session_id],
                    )?,
                    None => conn.execute("DELETE FROM llm_records", [])?,
                };
                Ok(changed)
            })
            .await
    }
}
