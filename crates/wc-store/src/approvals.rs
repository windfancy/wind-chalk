//! 审批决定审计（`approval_decisions`）：记录每次审批决议的 decided_by（human / turbo / rule / system / timeout）。

use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};

use crate::{Result, SqliteStore};

/// 一条审批决定记录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApprovalDecisionRow {
    pub id: String,
    pub approval_id: Option<String>,
    pub session_id: String,
    pub run_id: Option<String>,
    pub tool_name: String,
    pub args_hash: Option<String>,
    pub risk: Option<String>,
    pub rule_hit: Option<String>,
    pub decision: String,
    /// `human` / `turbo` / `rule` / `system` / `timeout`
    pub decided_by: String,
    pub reason: Option<String>,
    /// 模型审批的结构化建议（decision/reason/confidence/evidence_refs）。
    #[serde(default)]
    pub details_json: Option<String>,
    pub created_at: String,
}

/// 新建审批决定记录。
#[derive(Debug, Clone)]
pub struct NewApprovalDecision {
    pub approval_id: Option<String>,
    pub session_id: String,
    pub run_id: Option<String>,
    pub tool_name: String,
    pub args_hash: Option<String>,
    pub risk: Option<String>,
    pub rule_hit: Option<String>,
    pub decision: String,
    pub decided_by: String,
    pub reason: Option<String>,
    pub details_json: Option<String>,
}

fn decision_from_row(row: &Row<'_>) -> rusqlite::Result<ApprovalDecisionRow> {
    Ok(ApprovalDecisionRow {
        id: row.get(0)?,
        approval_id: row.get(1)?,
        session_id: row.get(2)?,
        run_id: row.get(3)?,
        tool_name: row.get(4)?,
        args_hash: row.get(5)?,
        risk: row.get(6)?,
        rule_hit: row.get(7)?,
        decision: row.get(8)?,
        decided_by: row.get(9)?,
        reason: row.get(10)?,
        details_json: row.get(11)?,
        created_at: row.get(12)?,
    })
}

const COLUMNS: &str = "id, approval_id, session_id, run_id, tool_name, args_hash, risk, rule_hit, decision, decided_by, reason, details_json, created_at";

impl SqliteStore {
    pub async fn insert_approval_decision(
        &self,
        input: NewApprovalDecision,
    ) -> Result<ApprovalDecisionRow> {
        let id = wc_core::ids::new_id("apd");
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO approval_decisions (id, approval_id, session_id, run_id, tool_name, args_hash, risk, rule_hit, decision, decided_by, reason, details_json, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                    params![
                        id,
                        input.approval_id,
                        input.session_id,
                        input.run_id,
                        input.tool_name,
                        input.args_hash,
                        input.risk,
                        input.rule_hit,
                        input.decision,
                        input.decided_by,
                        input.reason,
                        input.details_json,
                        now,
                    ],
                )?;
                let row = conn.query_row(
                    &format!("SELECT {COLUMNS} FROM approval_decisions WHERE id = ?1"),
                    params![id],
                    decision_from_row,
                )?;
                Ok(row)
            })
            .await
    }

    /// 列出审批决定（按时间倒序；可按会话过滤）。
    /// 按会话 + 业务类型（如 `finding_review`）查询审批/审核记录，避免被大量工具审批挤掉。
    pub async fn list_approval_decisions_for_tool(
        &self,
        session_id: &str,
        tool_name: &str,
        limit: usize,
    ) -> Result<Vec<ApprovalDecisionRow>> {
        let session_id = session_id.to_string();
        let tool_name = tool_name.to_string();
        let limit = limit.clamp(1, 1000) as i64;
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {COLUMNS} FROM approval_decisions WHERE session_id = ?1 AND tool_name = ?2 ORDER BY created_at DESC, rowid DESC LIMIT ?3"
                ))?;
                let rows = stmt
                    .query_map(rusqlite::params![session_id, tool_name, limit], decision_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
    }

    pub async fn list_approval_decisions(
        &self,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ApprovalDecisionRow>> {
        let session_id = session_id.map(str::to_string);
        let limit = limit.clamp(1, 500) as i64;
        self.db()
            .run(move |conn| {
                let (sql, values): (String, Vec<rusqlite::types::Value>) = match session_id {
                    Some(session_id) => (
                        format!(
                            "SELECT {COLUMNS} FROM approval_decisions WHERE session_id = ?1 ORDER BY created_at DESC, rowid DESC LIMIT ?2"
                        ),
                        vec![
                            rusqlite::types::Value::Text(session_id),
                            rusqlite::types::Value::Integer(limit),
                        ],
                    ),
                    None => (
                        format!(
                            "SELECT {COLUMNS} FROM approval_decisions ORDER BY created_at DESC, rowid DESC LIMIT ?1"
                        ),
                        vec![rusqlite::types::Value::Integer(limit)],
                    ),
                };
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(values), decision_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
    }

    /// 清理旧的审批决定（保留最近 `keep` 条）。
    pub async fn prune_approval_decisions(&self, keep: usize) -> Result<()> {
        let keep = keep.clamp(1, 100_000) as i64;
        self.db()
            .run(move |conn| {
                conn.execute(
                    "DELETE FROM approval_decisions WHERE id NOT IN (
                        SELECT id FROM approval_decisions ORDER BY created_at DESC, rowid DESC LIMIT ?1
                     )",
                    params![keep],
                )?;
                Ok(())
            })
            .await
    }
}
