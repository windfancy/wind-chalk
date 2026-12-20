//! 任务白板（`board_tasks`）与关键情报共享（`board_findings`）。
//!
//! 任务状态：`pending`（待下发）→ `dispatched`（已下发）→ `in_progress`（进行中）
//! → `review`（待验收）→ `done`（验收通过）/ `rejected`（驳回）/ `failed`（失败）。

use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};

use crate::{Result, SqliteStore};

/// finding 验证状态（与前端/API 共用）。
pub const FINDING_VERIFICATION_STATUSES: [&str; 4] =
    ["unverified", "needs_retest", "verified", "false_positive"];
/// POE（Proof of Exploit / 证据强度）档位。
pub const FINDING_POE_LEVELS: [&str; 3] = ["poc", "exploit", "confirmed"];

/// 任务白板上的一条任务。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BoardTask {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub plan_node_key: Option<String>,
    pub title: String,
    pub description: Option<String>,
    pub acceptance: Option<String>,
    pub status: String,
    pub owner: Option<String>,
    pub priority: i64,
    pub result_summary: Option<String>,
    pub review_note: Option<String>,
    pub created_by: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub position: i64,
}

/// 新建任务输入。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct NewBoardTask {
    pub session_id: String,
    pub run_id: Option<String>,
    pub plan_node_key: Option<String>,
    pub title: String,
    pub description: Option<String>,
    pub acceptance: Option<String>,
    pub status: Option<String>,
    pub owner: Option<String>,
    #[serde(default)]
    pub priority: i64,
    pub created_by: Option<String>,
}

/// 任务更新（`None` = 不改）。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BoardTaskPatch {
    pub title: Option<String>,
    pub description: Option<String>,
    pub acceptance: Option<String>,
    pub status: Option<String>,
    pub owner: Option<String>,
    pub priority: Option<i64>,
    pub result_summary: Option<String>,
    pub review_note: Option<String>,
    pub position: Option<i64>,
}

/// 一条关键情报。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BoardFinding {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    pub kind: String,
    pub content: String,
    pub source: Option<String>,
    pub created_at: String,
    #[serde(default = "finding_default_status")]
    pub verification_status: String,
    #[serde(default = "finding_default_poe")]
    pub poe_level: String,
    #[serde(default)]
    pub verification_note: Option<String>,
    #[serde(default)]
    pub evidence_ids: Vec<String>,
    #[serde(default)]
    pub verified_by: Option<String>,
    #[serde(default)]
    pub verified_at: Option<String>,
    #[serde(default)]
    pub retest_count: i64,
    #[serde(default)]
    pub retest_task_id: Option<String>,
    #[serde(default)]
    pub last_retested_at: Option<String>,
}

fn finding_default_status() -> String {
    "unverified".to_string()
}

fn finding_default_poe() -> String {
    "poc".to_string()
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

/// 新建情报输入。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct NewBoardFinding {
    pub session_id: String,
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    pub content: String,
    pub source: Option<String>,
}

fn task_from_row(row: &Row<'_>) -> rusqlite::Result<BoardTask> {
    Ok(BoardTask {
        id: row.get(0)?,
        session_id: row.get(1)?,
        run_id: row.get(2)?,
        plan_node_key: row.get(3)?,
        title: row.get(4)?,
        description: row.get(5)?,
        acceptance: row.get(6)?,
        status: row.get(7)?,
        owner: row.get(8)?,
        priority: row.get(9)?,
        result_summary: row.get(10)?,
        review_note: row.get(11)?,
        created_by: row.get(12)?,
        created_at: row.get(13)?,
        updated_at: row.get(14)?,
        position: row.get(15)?,
    })
}

fn parse_evidence_ids(text: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(text).unwrap_or_default()
}

fn serialize_evidence_ids(ids: &[String]) -> String {
    serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_string())
}

fn finding_from_row(row: &Row<'_>) -> rusqlite::Result<BoardFinding> {
    let evidence: String = row.get(12)?;
    Ok(BoardFinding {
        id: row.get(0)?,
        session_id: row.get(1)?,
        run_id: row.get(2)?,
        task_id: row.get(3)?,
        kind: row.get(4)?,
        content: row.get(5)?,
        source: row.get(6)?,
        created_at: row.get(7)?,
        verification_status: row.get(8)?,
        poe_level: row.get(9)?,
        verification_note: row.get(10)?,
        evidence_ids: parse_evidence_ids(&evidence),
        verified_by: row.get(11)?,
        verified_at: row.get(13)?,
        retest_count: row.get(14)?,
        retest_task_id: row.get(15)?,
        last_retested_at: row.get(16)?,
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

const TASK_COLUMNS: &str = "id, session_id, run_id, plan_node_key, title, description, acceptance, status, owner, priority, result_summary, review_note, created_by, created_at, updated_at, position";
const FINDING_COLUMNS: &str = "id, session_id, run_id, task_id, kind, content, source, created_at, verification_status, poe_level, verification_note, verified_by, evidence_ids, verified_at, retest_count, retest_task_id, last_retested_at";

impl SqliteStore {
    /// 列出会话的任务白板（按 position, 创建时间）。
    pub async fn list_board_tasks(&self, session_id: &str) -> Result<Vec<BoardTask>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {TASK_COLUMNS} FROM board_tasks WHERE session_id = ?1 ORDER BY position, created_at"
                ))?;
                let rows = stmt
                    .query_map(params![session_id], task_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
    }

    /// 取一条任务。
    pub async fn get_board_task(&self, id: &str) -> Result<Option<BoardTask>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {TASK_COLUMNS} FROM board_tasks WHERE id = ?1"
                ))?;
                let mut rows = stmt.query_map(params![id], task_from_row)?;
                Ok(rows.next().transpose()?)
            })
            .await
    }

    /// 新建任务（position 自动排在末尾）。
    pub async fn create_board_task(&self, input: NewBoardTask) -> Result<BoardTask> {
        let id = wc_core::ids::new_id("task");
        let now = wc_core::clock::now_rfc3339();
        let status = input
            .status
            .filter(|status| !status.trim().is_empty())
            .unwrap_or_else(|| "pending".to_string());
        let title = input.title.trim().to_string();
        self.db()
            .run(move |conn| {
                let next: i64 = conn.query_row(
                    "SELECT COALESCE(MAX(position), -1) + 1 FROM board_tasks WHERE session_id = ?1",
                    params![input.session_id],
                    |row| row.get(0),
                )?;
                conn.execute(
                    "INSERT INTO board_tasks (id, session_id, run_id, plan_node_key, title, description, acceptance, status, owner, priority, result_summary, review_note, created_by, created_at, updated_at, position)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, NULL, ?11, ?12, ?12, ?13)",
                    params![
                        id,
                        input.session_id,
                        input.run_id,
                        input.plan_node_key,
                        title,
                        input.description,
                        input.acceptance,
                        status,
                        input.owner,
                        input.priority,
                        input.created_by,
                        now,
                        next,
                    ],
                )?;
                let task = conn.query_row(
                    &format!("SELECT {TASK_COLUMNS} FROM board_tasks WHERE id = ?1"),
                    params![id],
                    task_from_row,
                )?;
                Ok(task)
            })
            .await
    }

    /// 更新任务字段（返回更新后的任务；不存在返回 None）。
    pub async fn update_board_task(
        &self,
        id: &str,
        patch: BoardTaskPatch,
    ) -> Result<Option<BoardTask>> {
        let id = id.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {TASK_COLUMNS} FROM board_tasks WHERE id = ?1"
                ))?;
                let mut rows = stmt.query_map(params![id], task_from_row)?;
                let Some(mut task) = rows.next().transpose()? else {
                    return Ok(None);
                };
                if let Some(title) = patch.title {
                    task.title = title.trim().to_string();
                }
                if let Some(description) = patch.description {
                    task.description = Some(description);
                }
                if let Some(acceptance) = patch.acceptance {
                    task.acceptance = Some(acceptance);
                }
                if let Some(status) = patch.status {
                    task.status = status.trim().to_string();
                }
                if let Some(owner) = patch.owner {
                    task.owner = Some(owner);
                }
                if let Some(priority) = patch.priority {
                    task.priority = priority;
                }
                if let Some(result_summary) = patch.result_summary {
                    task.result_summary = Some(result_summary);
                }
                if let Some(review_note) = patch.review_note {
                    task.review_note = Some(review_note);
                }
                if let Some(position) = patch.position {
                    task.position = position;
                }
                task.updated_at = now;
                conn.execute(
                    "UPDATE board_tasks SET title = ?2, description = ?3, acceptance = ?4, status = ?5, owner = ?6, priority = ?7, result_summary = ?8, review_note = ?9, updated_at = ?10, position = ?11 WHERE id = ?1",
                    params![
                        task.id,
                        task.title,
                        task.description,
                        task.acceptance,
                        task.status,
                        task.owner,
                        task.priority,
                        task.result_summary,
                        task.review_note,
                        task.updated_at,
                        task.position,
                    ],
                )?;
                Ok(Some(task))
            })
            .await
    }

    /// 删除任务（同时清掉它关联的情报引用 task_id）。
    pub async fn delete_board_task(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "UPDATE board_findings SET task_id = NULL WHERE task_id = ?1",
                    params![id],
                )?;
                let changed = conn.execute("DELETE FROM board_tasks WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    /// 按计划节点同步任务：同 (session_id, plan_node_key) 已存在则更新，否则新建。
    #[allow(clippy::too_many_arguments)]
    pub async fn sync_plan_board_task(
        &self,
        session_id: &str,
        run_id: Option<&str>,
        plan_node_key: &str,
        title: &str,
        description: Option<&str>,
        acceptance: Option<&str>,
        owner: Option<&str>,
        position: i64,
        status: &str,
    ) -> Result<BoardTask> {
        let session_id = session_id.to_string();
        let run_id = run_id.map(str::to_string);
        let plan_node_key = plan_node_key.to_string();
        let title = title.to_string();
        let description = description.map(str::to_string);
        let acceptance = acceptance.map(str::to_string);
        let owner = owner.map(str::to_string);
        let status = status.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {TASK_COLUMNS} FROM board_tasks WHERE session_id = ?1 AND plan_node_key = ?2"
                ))?;
                let mut rows = stmt.query_map(params![session_id, plan_node_key], task_from_row)?;
                if let Some(mut task) = rows.next().transpose()? {
                    conn.execute(
                        "UPDATE board_tasks SET run_id = ?2, title = ?3, description = ?4, acceptance = ?5, owner = ?6, position = ?7, updated_at = ?8 WHERE id = ?1",
                        params![
                            task.id,
                            run_id,
                            title,
                            description,
                            acceptance,
                            owner,
                            position,
                            now,
                        ],
                    )?;
                    task.run_id = run_id;
                    task.title = title;
                    task.description = description;
                    task.acceptance = acceptance;
                    task.owner = owner;
                    task.position = position;
                    task.updated_at = now;
                    return Ok(task);
                }
                let id = wc_core::ids::new_id("task");
                conn.execute(
                    "INSERT INTO board_tasks (id, session_id, run_id, plan_node_key, title, description, acceptance, status, owner, priority, result_summary, review_note, created_by, created_at, updated_at, position)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, NULL, NULL, 'planner', ?10, ?10, ?11)",
                    params![
                        id,
                        session_id,
                        run_id,
                        plan_node_key,
                        title,
                        description,
                        acceptance,
                        status,
                        owner,
                        now,
                        position,
                    ],
                )?;
                let task = conn.query_row(
                    &format!("SELECT {TASK_COLUMNS} FROM board_tasks WHERE id = ?1"),
                    params![id],
                    task_from_row,
                )?;
                Ok(task)
            })
            .await
    }

    /// 按计划节点更新任务状态（可选写 result_summary / status 覆盖）。
    #[allow(clippy::too_many_arguments)]
    pub async fn set_board_task_status_by_node(
        &self,
        session_id: &str,
        plan_node_key: &str,
        status: &str,
        result_summary: Option<&str>,
        review_note: Option<&str>,
        force_status: Option<&str>,
    ) -> Result<()> {
        let session_id = session_id.to_string();
        let plan_node_key = plan_node_key.to_string();
        let status = status.to_string();
        let result_summary = result_summary.map(str::to_string);
        let review_note = review_note.map(str::to_string);
        let force_status = force_status.map(str::to_string);
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "UPDATE board_tasks SET status = COALESCE(?3, ?4), result_summary = COALESCE(?5, result_summary), review_note = COALESCE(?6, review_note), updated_at = ?7 WHERE session_id = ?1 AND plan_node_key = ?2",
                    params![session_id, plan_node_key, force_status, status, result_summary, review_note, now],
                )?;
                Ok(())
            })
            .await
    }

    /// 列出会话的关键情报（按时间倒序）。
    pub async fn list_board_findings(&self, session_id: &str) -> Result<Vec<BoardFinding>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {FINDING_COLUMNS} FROM board_findings WHERE session_id = ?1 ORDER BY created_at DESC, id DESC"
                ))?;
                let rows = stmt
                    .query_map(params![session_id], finding_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
    }

    /// 按 id 取一条关键情报。
    pub async fn get_board_finding(&self, id: &str) -> Result<Option<BoardFinding>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {FINDING_COLUMNS} FROM board_findings WHERE id = ?1"
                ))?;
                let mut rows = stmt.query_map(params![id], finding_from_row)?;
                Ok(rows.next().transpose()?)
            })
            .await
    }

    /// 添加一条关键情报。
    pub async fn add_board_finding(&self, input: NewBoardFinding) -> Result<BoardFinding> {
        let id = wc_core::ids::new_id("find");
        let now = wc_core::clock::now_rfc3339();
        let kind = input
            .kind
            .filter(|kind| !kind.trim().is_empty())
            .unwrap_or_else(|| "insight".to_string());
        let content = input.content.trim().to_string();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO board_findings (id, session_id, run_id, task_id, kind, content, source, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        id,
                        input.session_id,
                        input.run_id,
                        input.task_id,
                        kind,
                        content,
                        input.source,
                        now,
                    ],
                )?;
                let finding = conn.query_row(
                    &format!("SELECT {FINDING_COLUMNS} FROM board_findings WHERE id = ?1"),
                    params![id],
                    finding_from_row,
                )?;
                Ok(finding)
            })
            .await
    }

    /// 更新 finding 的验证/POE/重测字段（`None` 不改）。
    pub async fn update_finding_verification(
        &self,
        id: &str,
        patch: FindingVerificationPatch,
    ) -> Result<Option<BoardFinding>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {FINDING_COLUMNS} FROM board_findings WHERE id = ?1"
                ))?;
                let mut rows = stmt.query_map(params![id], finding_from_row)?;
                let Some(mut finding) = rows.next().transpose()? else {
                    return Ok(None);
                };
                if let Some(status) = patch.verification_status {
                    finding.verification_status = status;
                }
                if let Some(poe) = patch.poe_level {
                    finding.poe_level = poe;
                }
                if let Some(note) = patch.verification_note {
                    finding.verification_note = if note.trim().is_empty() {
                        None
                    } else {
                        Some(note.trim().to_string())
                    };
                }
                if let Some(evidence) = patch.evidence_ids {
                    finding.evidence_ids = evidence;
                }
                if let Some(by) = patch.verified_by {
                    finding.verified_by = if by.trim().is_empty() {
                        None
                    } else {
                        Some(by.trim().to_string())
                    };
                }
                if let Some(at) = patch.verified_at {
                    finding.verified_at = if at.trim().is_empty() {
                        None
                    } else {
                        Some(at.trim().to_string())
                    };
                }
                if let Some(count) = patch.retest_count {
                    finding.retest_count = count;
                }
                if let Some(task_id) = patch.retest_task_id {
                    finding.retest_task_id = if task_id.trim().is_empty() {
                        None
                    } else {
                        Some(task_id.trim().to_string())
                    };
                }
                if let Some(at) = patch.last_retested_at {
                    finding.last_retested_at = if at.trim().is_empty() {
                        None
                    } else {
                        Some(at.trim().to_string())
                    };
                }
                conn.execute(
                    "UPDATE board_findings SET verification_status = ?2, poe_level = ?3, verification_note = ?4, evidence_ids = ?5, verified_by = ?6, verified_at = ?7, retest_count = ?8, retest_task_id = ?9, last_retested_at = ?10 WHERE id = ?1",
                    params![
                        finding.id,
                        finding.verification_status,
                        finding.poe_level,
                        finding.verification_note,
                        serialize_evidence_ids(&finding.evidence_ids),
                        finding.verified_by,
                        finding.verified_at,
                        finding.retest_count,
                        finding.retest_task_id,
                        finding.last_retested_at,
                    ],
                )?;
                Ok(Some(finding))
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
