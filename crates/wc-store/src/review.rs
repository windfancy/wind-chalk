//! finding 审核状态（`finding_reviews`）与验证/重测历史（`finding_verifications`）。
//!
//! 0.1.1 从 `board.rs` 拆出：情报正文（`board_findings`）与审核状态分开存，
//! 状态机迁移（验证 / POE / 重测 / 重开）集中在这里和 `wc-server::api::review`。

use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};

use crate::{Result, SqliteStore};

/// finding 验证状态（与前端/API 共用）。
pub const FINDING_VERIFICATION_STATUSES: [&str; 4] =
    ["unverified", "needs_retest", "verified", "false_positive"];
/// POE（Proof of Exploit / 证据强度）档位。
pub const FINDING_POE_LEVELS: [&str; 3] = ["poc", "exploit", "confirmed"];

/// 一条 finding 的审核状态（0.1.1 独立实体，与情报正文分离）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FindingReview {
    pub finding_id: String,
    pub verification_status: String,
    pub poe_level: String,
    pub verification_note: Option<String>,
    pub evidence_ids: Vec<String>,
    pub verified_by: Option<String>,
    pub verified_at: Option<String>,
    pub retest_count: i64,
    pub retest_task_id: Option<String>,
    pub last_retested_at: Option<String>,
}

/// 一次 finding 验证/重测历史。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FindingVerificationRow {
    pub id: String,
    pub finding_id: String,
    /// `verify` / `false_positive` / `needs_retest` / `reopen` / `retest_requested`
    pub action: String,
    pub from_status: Option<String>,
    pub to_status: String,
    pub poe_level: Option<String>,
    pub note: Option<String>,
    pub evidence_ids: Vec<String>,
    pub actor: Option<String>,
    pub task_id: Option<String>,
    pub created_at: String,
}

/// 新建一条验证历史。
#[derive(Debug, Clone)]
pub struct NewFindingVerification {
    pub finding_id: String,
    pub action: String,
    pub from_status: Option<String>,
    pub to_status: String,
    pub poe_level: Option<String>,
    pub note: Option<String>,
    pub evidence_ids: Vec<String>,
    pub actor: Option<String>,
    pub task_id: Option<String>,
}

/// 更新 finding 的验证/POE/重测字段（`None` = 不改）。
#[derive(Debug, Clone, Default)]
pub struct FindingVerificationPatch {
    pub verification_status: Option<String>,
    pub poe_level: Option<String>,
    pub verification_note: Option<String>,
    pub evidence_ids: Option<Vec<String>>,
    pub verified_by: Option<String>,
    pub verified_at: Option<String>,
    pub retest_count: Option<i64>,
    pub retest_task_id: Option<String>,
    pub last_retested_at: Option<String>,
}

fn parse_evidence_ids(text: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(text).unwrap_or_default()
}

fn serialize_evidence_ids(ids: &[String]) -> String {
    serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_string())
}

fn review_from_row(row: &Row<'_>) -> rusqlite::Result<FindingReview> {
    let evidence: String = row.get(4)?;
    Ok(FindingReview {
        finding_id: row.get(0)?,
        verification_status: row.get(1)?,
        poe_level: row.get(2)?,
        verification_note: row.get(3)?,
        evidence_ids: parse_evidence_ids(&evidence),
        verified_by: row.get(5)?,
        verified_at: row.get(6)?,
        retest_count: row.get(7)?,
        retest_task_id: row.get(8)?,
        last_retested_at: row.get(9)?,
    })
}

fn verification_from_row(row: &Row<'_>) -> rusqlite::Result<FindingVerificationRow> {
    let evidence: String = row.get(7)?;
    Ok(FindingVerificationRow {
        id: row.get(0)?,
        finding_id: row.get(1)?,
        action: row.get(2)?,
        from_status: row.get(3)?,
        to_status: row.get(4)?,
        poe_level: row.get(5)?,
        note: row.get(6)?,
        evidence_ids: parse_evidence_ids(&evidence),
        actor: row.get(8)?,
        task_id: row.get(9)?,
        created_at: row.get(10)?,
    })
}

const REVIEW_COLUMNS: &str = "finding_id, verification_status, poe_level, verification_note, evidence_ids, verified_by, verified_at, retest_count, retest_task_id, last_retested_at";

/// 给新建的 finding 写入默认审核状态（`unverified` / `poc`）。
/// 由 `board.rs` 的 `add_board_finding` 在同一事务里调用。
pub(crate) fn ensure_default_review(
    conn: &rusqlite::Connection,
    finding_id: &str,
    now: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO finding_reviews (finding_id, verification_status, poe_level, evidence_ids, retest_count, updated_at)
         VALUES (?1, 'unverified', 'poc', '[]', 0, ?2)",
        params![finding_id, now],
    )?;
    Ok(())
}

impl SqliteStore {
    /// 列出某会话所有 finding 的审核状态（0.1.1）。
    pub async fn list_finding_reviews(&self, session_id: &str) -> Result<Vec<FindingReview>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT r.finding_id, r.verification_status, r.poe_level, r.verification_note,
                            r.evidence_ids, r.verified_by, r.verified_at, r.retest_count,
                            r.retest_task_id, r.last_retested_at
                     FROM finding_reviews r
                     JOIN board_findings f ON f.id = r.finding_id
                     WHERE f.session_id = ?1",
                )?;
                let rows = stmt.query_map(params![session_id], review_from_row)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
    }

    /// 读取一条 finding 的审核状态（0.1.1）。
    pub async fn get_finding_review(&self, id: &str) -> Result<Option<FindingReview>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {REVIEW_COLUMNS} FROM finding_reviews WHERE finding_id = ?1"
                ))?;
                let mut rows = stmt.query_map(params![id], review_from_row)?;
                Ok(rows.next().transpose()?)
            })
            .await
    }

    /// 更新 finding 的验证/POE/重测字段（`None` 不改）。
    pub async fn update_finding_verification(
        &self,
        id: &str,
        patch: FindingVerificationPatch,
    ) -> Result<Option<FindingReview>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {REVIEW_COLUMNS} FROM finding_reviews WHERE finding_id = ?1"
                ))?;
                let mut rows = stmt.query_map(params![id], review_from_row)?;
                let Some(mut review) = rows.next().transpose()? else {
                    return Ok(None);
                };
                if let Some(status) = patch.verification_status {
                    review.verification_status = status;
                }
                if let Some(poe) = patch.poe_level {
                    review.poe_level = poe;
                }
                if let Some(note) = patch.verification_note {
                    review.verification_note = if note.trim().is_empty() {
                        None
                    } else {
                        Some(note.trim().to_string())
                    };
                }
                if let Some(evidence) = patch.evidence_ids {
                    review.evidence_ids = evidence;
                }
                if let Some(by) = patch.verified_by {
                    review.verified_by = if by.trim().is_empty() {
                        None
                    } else {
                        Some(by.trim().to_string())
                    };
                }
                if let Some(at) = patch.verified_at {
                    review.verified_at = if at.trim().is_empty() {
                        None
                    } else {
                        Some(at.trim().to_string())
                    };
                }
                if let Some(count) = patch.retest_count {
                    review.retest_count = count;
                }
                if let Some(task_id) = patch.retest_task_id {
                    review.retest_task_id = if task_id.trim().is_empty() {
                        None
                    } else {
                        Some(task_id.trim().to_string())
                    };
                }
                if let Some(at) = patch.last_retested_at {
                    review.last_retested_at = if at.trim().is_empty() {
                        None
                    } else {
                        Some(at.trim().to_string())
                    };
                }
                let now = wc_core::clock::now_rfc3339();
                conn.execute(
                    "UPDATE finding_reviews SET verification_status = ?2, poe_level = ?3, verification_note = ?4, evidence_ids = ?5, verified_by = ?6, verified_at = ?7, retest_count = ?8, retest_task_id = ?9, last_retested_at = ?10, updated_at = ?11 WHERE finding_id = ?1",
                    params![
                        review.finding_id,
                        review.verification_status,
                        review.poe_level,
                        review.verification_note,
                        serialize_evidence_ids(&review.evidence_ids),
                        review.verified_by,
                        review.verified_at,
                        review.retest_count,
                        review.retest_task_id,
                        review.last_retested_at,
                        now,
                    ],
                )?;
                Ok(Some(review))
            })
            .await
    }

    /// 追加一条 finding 验证/重测历史。
    pub async fn add_finding_verification(
        &self,
        input: NewFindingVerification,
    ) -> Result<FindingVerificationRow> {
        let id = wc_core::ids::new_id("fv");
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO finding_verifications (id, finding_id, action, from_status, to_status, poe_level, note, evidence_ids, actor, task_id, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        id,
                        input.finding_id,
                        input.action,
                        input.from_status,
                        input.to_status,
                        input.poe_level,
                        input.note,
                        serialize_evidence_ids(&input.evidence_ids),
                        input.actor,
                        input.task_id,
                        now,
                    ],
                )?;
                let row = conn.query_row(
                    "SELECT id, finding_id, action, from_status, to_status, poe_level, note, evidence_ids, actor, task_id, created_at FROM finding_verifications WHERE id = ?1",
                    params![id],
                    verification_from_row,
                )?;
                Ok(row)
            })
            .await
    }

    /// 列出某条 finding 的验证/重测历史（时间倒序）。
    pub async fn list_finding_verifications(
        &self,
        finding_id: &str,
    ) -> Result<Vec<FindingVerificationRow>> {
        let finding_id = finding_id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, finding_id, action, from_status, to_status, poe_level, note, evidence_ids, actor, task_id, created_at FROM finding_verifications WHERE finding_id = ?1 ORDER BY created_at DESC, rowid DESC",
                )?;
                let rows = stmt
                    .query_map(params![finding_id], verification_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
    }
}
