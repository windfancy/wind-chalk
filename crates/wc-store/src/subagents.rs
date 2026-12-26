//! 子代理编排元数据（`subagents` 表）。
//!
//! 子代理本身的消息、通道、审批、回放落在独立的子会话（`sessions.kind='subagent'`,
//! `parent_session_id=根会话`）；本表只存编排视角的状态/任务/结果概要。

use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};

use crate::{Result, SqliteStore};

/// 子代理状态。
pub const SUBAGENT_STATUSES: &[&str] = &["queued", "running", "done", "failed", "cancelled"];

/// 子代理运行记录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubagentRow {
    pub id: String,
    pub root_session_id: String,
    pub child_session_id: String,
    pub parent_run_id: Option<String>,
    pub task_id: Option<String>,
    pub name: String,
    pub role: String,
    pub profile: Option<String>,
    pub instruction: String,
    pub status: String,
    pub depth: i64,
    pub max_turns: Option<i64>,
    pub max_tokens: Option<i64>,
    pub result_summary: Option<String>,
    pub error: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub updated_at: String,
}

/// 新建子代理记录。
#[derive(Debug, Clone)]
pub struct NewSubagent {
    pub id: String,
    pub root_session_id: String,
    pub child_session_id: String,
    pub parent_run_id: Option<String>,
    pub task_id: Option<String>,
    pub name: String,
    pub role: String,
    pub profile: Option<String>,
    pub instruction: String,
    pub depth: i64,
    pub max_turns: Option<i64>,
    pub max_tokens: Option<i64>,
}

/// 更新子代理（`None` = 不改）。
#[derive(Debug, Clone, Default)]
pub struct SubagentPatch {
    pub status: Option<String>,
    pub result_summary: Option<String>,
    pub error: Option<String>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub profile: Option<String>,
}

const COLUMNS: &str = "id, root_session_id, child_session_id, parent_run_id, task_id, name, role, profile, instruction, status, depth, max_turns, max_tokens, result_summary, error, created_at, started_at, ended_at, updated_at";

fn row_to_subagent(row: &Row<'_>) -> rusqlite::Result<SubagentRow> {
    Ok(SubagentRow {
        id: row.get(0)?,
        root_session_id: row.get(1)?,
        child_session_id: row.get(2)?,
        parent_run_id: row.get(3)?,
        task_id: row.get(4)?,
        name: row.get(5)?,
        role: row.get(6)?,
        profile: row.get(7)?,
        instruction: row.get(8)?,
        status: row.get(9)?,
        depth: row.get(10)?,
        max_turns: row.get(11)?,
        max_tokens: row.get(12)?,
        result_summary: row.get(13)?,
        error: row.get(14)?,
        created_at: row.get(15)?,
        started_at: row.get(16)?,
        ended_at: row.get(17)?,
        updated_at: row.get(18)?,
    })
}

impl SqliteStore {
    /// 新建子代理记录（状态 queued）。
    pub async fn create_subagent(&self, input: NewSubagent) -> Result<SubagentRow> {
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO subagents (id, root_session_id, child_session_id, parent_run_id, task_id, name, role, profile, instruction, status, depth, max_turns, max_tokens, result_summary, error, created_at, started_at, ended_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'queued', ?10, ?11, ?12, NULL, NULL, ?13, NULL, NULL, ?13)",
                    params![
                        input.id,
                        input.root_session_id,
                        input.child_session_id,
                        input.parent_run_id,
                        input.task_id,
                        input.name,
                        input.role,
                        input.profile,
                        input.instruction,
                        input.depth,
                        input.max_turns,
                        input.max_tokens,
                        now,
                    ],
                )?;
                let row = conn.query_row(
                    &format!("SELECT {COLUMNS} FROM subagents WHERE id = ?1"),
                    params![input.id],
                    row_to_subagent,
                )?;
                Ok(row)
            })
            .await
    }

    /// 取一条子代理。
    pub async fn get_subagent(&self, id: &str) -> Result<Option<SubagentRow>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt =
                    conn.prepare(&format!("SELECT {COLUMNS} FROM subagents WHERE id = ?1"))?;
                let mut rows = stmt.query_map(params![id], row_to_subagent)?;
                Ok(rows.next().transpose()?)
            })
            .await
    }

    /// 按子会话 id 取子代理。
    pub async fn get_subagent_by_child_session(
        &self,
        child_session_id: &str,
    ) -> Result<Option<SubagentRow>> {
        let child_session_id = child_session_id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {COLUMNS} FROM subagents WHERE child_session_id = ?1"
                ))?;
                let mut rows = stmt.query_map(params![child_session_id], row_to_subagent)?;
                Ok(rows.next().transpose()?)
            })
            .await
    }

    /// 列出根会话下的子代理（按创建时间升序）。
    pub async fn list_subagents(&self, root_session_id: &str) -> Result<Vec<SubagentRow>> {
        let root = root_session_id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {COLUMNS} FROM subagents WHERE root_session_id = ?1 ORDER BY created_at ASC, rowid ASC"
                ))?;
                let rows = stmt
                    .query_map(params![root], row_to_subagent)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
    }

    /// 更新子代理字段，返回更新后的记录。
    pub async fn update_subagent(
        &self,
        id: &str,
        patch: SubagentPatch,
    ) -> Result<Option<SubagentRow>> {
        let id = id.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let mut stmt =
                    conn.prepare(&format!("SELECT {COLUMNS} FROM subagents WHERE id = ?1"))?;
                let mut rows = stmt.query_map(params![id], row_to_subagent)?;
                let Some(mut row) = rows.next().transpose()? else {
                    return Ok(None);
                };
                if let Some(status) = patch.status {
                    row.status = status;
                }
                if let Some(result_summary) = patch.result_summary {
                    row.result_summary = Some(result_summary);
                }
                if let Some(error) = patch.error {
                    row.error = Some(error);
                }
                if let Some(started_at) = patch.started_at {
                    row.started_at = Some(started_at);
                }
                if let Some(ended_at) = patch.ended_at {
                    row.ended_at = Some(ended_at);
                }
                if let Some(profile) = patch.profile {
                    row.profile = Some(profile);
                }
                row.updated_at = now;
                conn.execute(
                    "UPDATE subagents SET status = ?2, result_summary = ?3, error = ?4, started_at = ?5, ended_at = ?6, profile = ?7, updated_at = ?8 WHERE id = ?1",
                    params![
                        row.id,
                        row.status,
                        row.result_summary,
                        row.error,
                        row.started_at,
                        row.ended_at,
                        row.profile,
                        row.updated_at,
                    ],
                )?;
                Ok(Some(row))
            })
            .await
    }

    /// 删除根会话关联的子代理记录。
    pub async fn delete_subagents_for_root(&self, root_session_id: &str) -> Result<()> {
        let root = root_session_id.to_string();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "DELETE FROM subagents WHERE root_session_id = ?1",
                    params![root],
                )?;
                Ok(())
            })
            .await
    }

    /// 跨兄弟子代理检索执行过程（消息文本 / 工具调用参数与输出关键字）。
    #[allow(clippy::too_many_arguments)]
    pub async fn search_subagent_traces(
        &self,
        root_session_id: &str,
        exclude_child_session_id: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        let root = root_session_id.to_string();
        let exclude = exclude_child_session_id.map(str::to_string);
        let trimmed = query.trim();
        let pattern = format!(
            "%{}%",
            trimmed
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let needle = trimmed.to_lowercase();
        let limit = limit.clamp(1, 100) as i64;
        self.db()
            .run(move |conn| {
                let mut out = Vec::new();
                let mut stmt = conn.prepare(
                    "SELECT s.id, s.name, s.task_id, m.role, m.content_json, m.created_at
                     FROM messages m JOIN subagents s ON s.child_session_id = m.session_id
                     WHERE s.root_session_id = ?1
                       AND (?2 IS NULL OR m.session_id != ?2)
                       AND (m.content_json LIKE ?3 ESCAPE '\\')
                     ORDER BY m.created_at DESC, m.rowid DESC LIMIT ?4",
                )?;
                let rows = stmt.query_map(params![root, exclude, pattern, limit], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                })?;
                for row in rows {
                    let (subagent_id, name, task_id, role, content_json, created_at) = row?;
                    let content = wc_core::redact::scrub_secrets(&content_json);
                    let excerpt = excerpt_around(&content, &needle, 400);
                    out.push(serde_json::json!({
                        "subagent_id": subagent_id,
                        "name": name,
                        "task_id": task_id,
                        "role": role,
                        "excerpt": excerpt,
                        "created_at": created_at,
                    }));
                }
                Ok(out)
            })
            .await
    }

    /// 取某个子代理最近的消息过程（角色 + 内容片段）。
    pub async fn subagent_trace(
        &self,
        child_session_id: &str,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        let child = child_session_id.to_string();
        let limit = limit.clamp(1, 100) as i64;
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT role, content_json, created_at FROM (
                        SELECT rowid AS rid, role, content_json, created_at FROM messages
                        WHERE session_id = ?1 ORDER BY channel_seq DESC LIMIT ?2
                     ) ORDER BY rid ASC",
                )?;
                let rows = stmt.query_map(params![child, limit], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?;
                let mut out = Vec::new();
                for row in rows {
                    let (role, content_json, created_at) = row?;
                    let content = wc_core::redact::scrub_secrets(&content_json);
                    out.push(serde_json::json!({
                        "role": role,
                        "content": content.chars().take(1200).collect::<String>(),
                        "created_at": created_at,
                    }));
                }
                Ok(out)
            })
            .await
    }
}

/// 以首个命中位置为中心截取摘录（未命中则取开头）。
fn excerpt_around(content: &str, needle: &str, max_chars: usize) -> String {
    let chars: Vec<char> = content.chars().collect();
    if chars.len() <= max_chars {
        return content.to_string();
    }
    let hit_char = if needle.is_empty() {
        None
    } else {
        content
            .to_lowercase()
            .find(needle)
            .map(|byte_pos| content[..byte_pos.min(content.len())].chars().count())
    };
    let start = match hit_char {
        Some(hit) => hit.saturating_sub(max_chars / 3),
        None => 0,
    };
    chars.into_iter().skip(start).take(max_chars).collect()
}

