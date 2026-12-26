//! finding 审核状态（`finding_reviews`）、证据关联（`finding_evidence`）与验证/重测历史（`finding_verifications`）。
//!
//! 0.1.1 从 `board.rs` 拆出：情报正文（`board_findings`）与审核状态分开存；
//! 证据关联走真外键表 `finding_evidence`（不再有 JSON 字符串列）。
//! 状态机与角色权限在 store 层强制：模型只能申请 `unverified` / `needs_retest`，
//! `verified` 只能由 approver 内部路径落库，`verified`/`false_positive` 允许人工核验落库。

use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};

use crate::{Result, SqliteStore, StoreError};

/// finding 验证状态（与前端/API 共用）。
pub const FINDING_VERIFICATION_STATUSES: [&str; 4] =
    ["unverified", "needs_retest", "verified", "false_positive"];
/// POE（Proof of Exploit / 证据强度）档位。
pub const FINDING_POE_LEVELS: [&str; 3] = ["poc", "exploit", "confirmed"];
/// 漏洞修复状态（独立于“漏洞真实性核验”维度）。
pub const FINDING_FIX_STATUSES: [&str; 4] = ["unknown", "open", "fixed", "not_applicable"];

/// 谁在修改核验状态（权限分级）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationActor {
    /// 执行模型（`finding_update` 工具）：只能申请 unverified/needs_retest、写备注与绑定证据。
    Model,
    /// 服务端自动审核（approver）：可落 verified（须已校验证据引用）。
    Approver,
    /// 人工核验（/api/review）：可落 verified / false_positive。
    Human,
}

impl VerificationActor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Approver => "approver",
            Self::Human => "human",
        }
    }
}

/// 一条 finding 的审核状态（evidence_ids 由 `finding_evidence` 表读出）。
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

/// 一条 finding 的证据关联。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FindingEvidence {
    pub finding_id: String,
    pub evidence_id: String,
    pub source: String,
    pub created_at: String,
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
    /// 显式替换证据关联集合（替换 `finding_evidence` 行）。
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
    Ok(FindingReview {
        finding_id: row.get(0)?,
        verification_status: row.get(1)?,
        poe_level: row.get(2)?,
        verification_note: row.get(3)?,
        evidence_ids: Vec::new(),
        verified_by: row.get(4)?,
        verified_at: row.get(5)?,
        retest_count: row.get(6)?,
        retest_task_id: row.get(7)?,
        last_retested_at: row.get(8)?,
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

const REVIEW_COLUMNS: &str = "finding_id, verification_status, poe_level, verification_note, verified_by, verified_at, retest_count, retest_task_id, last_retested_at";

fn evidence_ids_of(conn: &rusqlite::Connection, finding_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT evidence_id FROM finding_evidence WHERE finding_id = ?1 ORDER BY created_at ASC, evidence_id ASC",
    )?;
    let rows = stmt.query_map(params![finding_id], |row| row.get::<_, String>(0))?;
    rows.collect()
}

/// 给新建的 finding 写入默认审核状态（`unverified` / `poc`）。
/// 由 `board.rs` 的 `add_board_finding` 在同一事务里调用。
pub(crate) fn ensure_default_review(
    conn: &rusqlite::Connection,
    finding_id: &str,
    now: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO finding_reviews (finding_id, verification_status, poe_level, retest_count, updated_at)
         VALUES (?1, 'unverified', 'poc', 0, ?2)",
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
                            r.verified_by, r.verified_at, r.retest_count,
                            r.retest_task_id, r.last_retested_at
                     FROM finding_reviews r
                     JOIN board_findings f ON f.id = r.finding_id
                     WHERE f.session_id = ?1",
                )?;
                let mut reviews = stmt
                    .query_map(params![session_id], review_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for review in &mut reviews {
                    review.evidence_ids = evidence_ids_of(conn, &review.finding_id)?;
                }
                Ok(reviews)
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
                let mut review = rows.next().transpose()?;
                if let Some(review) = &mut review {
                    review.evidence_ids = evidence_ids_of(conn, &review.finding_id)?;
                }
                Ok(review)
            })
            .await
    }

    /// 读取一条 finding 的证据关联列表。
    pub async fn list_finding_evidence(&self, finding_id: &str) -> Result<Vec<FindingEvidence>> {
        let finding_id = finding_id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT finding_id, evidence_id, source, created_at FROM finding_evidence
                     WHERE finding_id = ?1 ORDER BY created_at ASC, evidence_id ASC",
                )?;
                let rows = stmt.query_map(params![finding_id], |row| {
                    Ok(FindingEvidence {
                        finding_id: row.get(0)?,
                        evidence_id: row.get(1)?,
                        source: row.get(2)?,
                        created_at: row.get(3)?,
                    })
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
    }

    /// 给 finding 追加一条证据关联（证据必须存在）。
    pub async fn add_finding_evidence(
        &self,
        finding_id: &str,
        evidence_id: &str,
        source: &str,
    ) -> Result<()> {
        let finding_id = finding_id.to_string();
        let evidence_id = evidence_id.to_string();
        let source = source.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                ensure_finding_and_evidence(conn, &finding_id, &evidence_id)?;
                conn.execute(
                    "INSERT OR IGNORE INTO finding_evidence (finding_id, evidence_id, source, created_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![finding_id, evidence_id, source, now],
                )?;
                Ok(())
            })
            .await
    }

    /// 更新 finding 的验证/POE/重测字段（`None` 不改）。
    ///
    /// 校验枚举与角色权限：
    /// - `Model` 不能把状态改为 `verified` / `false_positive`；
    /// - `Approver` 只能落 `verified`（及保持/回退 `unverified`/`needs_retest`）；
    /// - `Human` 可落 `verified` / `false_positive`。
    pub async fn update_finding_verification(
        &self,
        id: &str,
        actor: VerificationActor,
        patch: FindingVerificationPatch,
    ) -> Result<Option<FindingReview>> {
        let id = id.to_string();
        if let Some(status) = &patch.verification_status {
            let status = status.trim();
            if !FINDING_VERIFICATION_STATUSES.contains(&status) {
                return Err(StoreError::Invalid(format!(
                    "非法核验状态: {status}（允许 {}）",
                    FINDING_VERIFICATION_STATUSES.join("/")
                )));
            }
            match actor {
                VerificationActor::Model
                    if status == "verified" || status == "false_positive" =>
                {
                    return Err(StoreError::Invalid(
                        "模型不能将 finding 标为 verified 或 false_positive，请提交证据等待人工/自动审核".into(),
                    ));
                }
                VerificationActor::Approver if status == "false_positive" => {
                    return Err(StoreError::Invalid(
                        "自动审核不能标为 false_positive，请留给人工确认".into(),
                    ));
                }
                _ => {}
            }
        }
        if let Some(poe) = &patch.poe_level
            && !FINDING_POE_LEVELS.contains(&poe.trim())
        {
            return Err(StoreError::Invalid(format!(
                "非法 poe_level: {poe}（允许 {}）",
                FINDING_POE_LEVELS.join("/")
            )));
        }
        self.db()
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                let mut stmt = transaction.prepare(&format!(
                    "SELECT {REVIEW_COLUMNS} FROM finding_reviews WHERE finding_id = ?1"
                ))?;
                let mut rows = stmt.query_map(params![id], review_from_row)?;
                let Some(mut review) = rows.next().transpose()? else {
                    return Ok(None);
                };
                drop(rows);
                drop(stmt);
                let now = wc_core::clock::now_rfc3339();
                if let Some(status) = patch.verification_status {
                    let status = status.trim().to_string();
                    if status == "verified" {
                        review.verified_by = patch
                            .verified_by
                            .clone()
                            .filter(|value| !value.trim().is_empty())
                            .or_else(|| Some(actor.as_str().to_string()));
                        review.verified_at = patch
                            .verified_at
                            .clone()
                            .filter(|value| !value.trim().is_empty())
                            .or_else(|| Some(now.clone()));
                    } else if status != review.verification_status {
                        review.verified_by = None;
                        review.verified_at = None;
                    }
                    review.verification_status = status;
                }
                if let Some(poe) = patch.poe_level {
                    review.poe_level = poe.trim().to_string();
                }
                if let Some(note) = patch.verification_note {
                    review.verification_note = if note.trim().is_empty() {
                        None
                    } else {
                        Some(note.trim().to_string())
                    };
                }
                if let Some(evidence) = patch.evidence_ids {
                    transaction.execute(
                        "DELETE FROM finding_evidence WHERE finding_id = ?1",
                        params![id],
                    )?;
                    for evidence_id in evidence {
                        if evidence_id.trim().is_empty() {
                            continue;
                        }
                        ensure_finding_and_evidence(&transaction, &id, &evidence_id)?;
                        transaction.execute(
                            "INSERT OR IGNORE INTO finding_evidence (finding_id, evidence_id, source, created_at)
                             VALUES (?1, ?2, ?3, ?4)",
                            params![id, evidence_id, actor.as_str(), now],
                        )?;
                    }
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
                transaction.execute(
                    "UPDATE finding_reviews SET verification_status = ?2, poe_level = ?3, verification_note = ?4, verified_by = ?5, verified_at = ?6, retest_count = ?7, retest_task_id = ?8, last_retested_at = ?9, updated_at = ?10 WHERE finding_id = ?1",
                    params![
                        review.finding_id,
                        review.verification_status,
                        review.poe_level,
                        review.verification_note,
                        review.verified_by,
                        review.verified_at,
                        review.retest_count,
                        review.retest_task_id,
                        review.last_retested_at,
                        now,
                    ],
                )?;
                review.evidence_ids = evidence_ids_of(&transaction, &id)?;
                transaction.commit()?;
                Ok(Some(review))
            })
            .await
    }

    /// 更新 finding 的修复复测状态（`fix_status`：unknown/open/fixed/not_applicable）。
    pub async fn set_finding_fix_status(&self, finding_id: &str, fix_status: &str) -> Result<bool> {
        let fix_status = fix_status.trim().to_string();
        if fix_status != "unknown" && !FINDING_FIX_STATUSES.contains(&fix_status.as_str()) {
            return Err(StoreError::Invalid(format!(
                "非法 fix_status: {fix_status}（允许 {}）",
                FINDING_FIX_STATUSES.join("/")
            )));
        }
        let finding_id = finding_id.to_string();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE board_findings SET fix_status = ?2 WHERE id = ?1",
                    params![finding_id, fix_status],
                )?;
                Ok(changed > 0)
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

/// 校验 finding 与 evidence 都存在（避免外键错误以 SQL 原文形式冒泡）。
fn ensure_finding_and_evidence(
    conn: &rusqlite::Connection,
    finding_id: &str,
    evidence_id: &str,
) -> Result<()> {
    let finding: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM board_findings WHERE id = ?1",
            params![finding_id],
            |row| row.get(0),
        )
        .ok();
    if finding.is_none() {
        return Err(StoreError::NotFound(format!("finding 不存在: {finding_id}")));
    }
    let evidence: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM evidence WHERE id = ?1",
            params![evidence_id],
            |row| row.get(0),
        )
        .ok();
    if evidence.is_none() {
        return Err(StoreError::Invalid(format!("证据不存在: {evidence_id}")));
    }
    Ok(())
}
