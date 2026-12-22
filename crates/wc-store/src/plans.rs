//! 计划、节点、评估、压缩记录与运行检查点的仓储（M3）。

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::store_channel::SqliteStore;
use crate::{Result, StoreError};

/// 待落库的计划。
#[derive(Debug, Clone)]
pub struct NewPlan {
    pub id: String,
    pub session_id: String,
    pub run_id: String,
    pub objective: String,
    pub revision: i64,
    pub status: String,
    pub analysis: Option<String>,
    /// 规划时冻结的授权范围快照（JSON：`{entries, mode}`）；无范围环境为 `None`。
    pub scope_snapshot_json: Option<String>,
    /// goal 级状态：`pending` / `met` / `unmet`。
    pub goal_status: Option<String>,
    /// 已执行的增量重规划轮数。
    pub loop_count: i64,
    /// goal 级验收判据快照（JSON 字符串数组）。
    pub goal_criteria_json: Option<String>,
    pub nodes: Vec<NewPlanNode>,
}

/// 待落库的计划节点。
#[derive(Debug, Clone)]
pub struct NewPlanNode {
    pub node_key: String,
    pub title: String,
    pub kind: String,
    pub status: String,
    pub depends_on: Vec<String>,
    pub tool_hint: Option<String>,
    pub acceptance_json: Option<String>,
    /// 攻击意图（JSON：`AttackIntent`）；通用工程节点为 `None`。
    pub intent_json: Option<String>,
    /// 锚定的资产 id 列表（规划时已校验存在且在当前授权范围内）。
    pub asset_ids: Vec<String>,
    /// 节点验收判定（JSON：`Verdict`）。
    pub verdict_json: Option<String>,
    pub attempts: i64,
    pub position: i64,
}

/// 计划行 + 节点行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanRow {
    pub id: String,
    pub session_id: String,
    pub run_id: String,
    pub objective: String,
    pub revision: i64,
    pub status: String,
    pub analysis: Option<String>,
    pub scope_snapshot_json: Option<String>,
    pub goal_status: Option<String>,
    pub loop_count: i64,
    pub goal_criteria_json: Option<String>,
    pub created_at: String,
    pub nodes: Vec<PlanNodeRow>,
}

/// 计划节点行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanNodeRow {
    pub node_key: String,
    pub title: String,
    pub kind: String,
    pub status: String,
    pub depends_on: Vec<String>,
    pub tool_hint: Option<String>,
    pub acceptance_json: Option<String>,
    pub intent_json: Option<String>,
    pub asset_ids: Vec<String>,
    pub verdict_json: Option<String>,
    pub attempts: i64,
    pub position: i64,
}

/// 一条计划修订记录（写 `plan_revisions`）。
#[derive(Debug, Clone)]
pub struct NewPlanRevision {
    pub plan_id: String,
    pub revision: i64,
    pub loop_count: i64,
    pub reason: String,
    pub gaps: Vec<String>,
    pub changes_json: Option<String>,
}

/// 计划修订行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanRevisionRow {
    pub id: i64,
    pub plan_id: String,
    pub revision: i64,
    pub loop_count: i64,
    pub reason: String,
    pub gaps: Vec<String>,
    pub changes_json: Option<String>,
    pub created_at: String,
}

/// 评估记录（写 `evaluations`）。
#[derive(Debug, Clone)]
pub struct NewEvaluation {
    pub session_id: String,
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    pub criterion_id: Option<String>,
    pub passed: bool,
    pub evidence_refs: Vec<String>,
    pub reason: String,
    pub source: String,
}

/// 压缩记录（写 `context_compactions`）。
#[derive(Debug, Clone)]
pub struct NewCompaction {
    pub session_id: String,
    pub run_id: Option<String>,
    pub manager: String,
    pub threshold: i64,
    pub tokens_before: Option<i64>,
    pub tokens_after: Option<i64>,
    pub messages_before: Option<i64>,
    pub messages_after: Option<i64>,
    pub status: String,
    pub reason: Option<String>,
}

impl SqliteStore {
    /// 保存计划及其节点（同 id 覆盖节点集）。
    pub async fn save_plan(&self, plan: NewPlan) -> Result<()> {
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                transaction.execute(
                    "INSERT INTO plans(id, session_id, run_id, objective, revision, status, analysis_json,
                                        scope_snapshot_json, goal_status, loop_count, goal_criteria_json,
                                        created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                     ON CONFLICT(id) DO UPDATE SET
                         objective = excluded.objective,
                         revision = excluded.revision,
                         status = excluded.status,
                         analysis_json = excluded.analysis_json,
                         scope_snapshot_json = excluded.scope_snapshot_json,
                         goal_status = excluded.goal_status,
                         loop_count = excluded.loop_count,
                         goal_criteria_json = excluded.goal_criteria_json",
                    params![
                        plan.id,
                        plan.session_id,
                        plan.run_id,
                        plan.objective,
                        plan.revision,
                        plan.status,
                        plan.analysis,
                        plan.scope_snapshot_json,
                        plan.goal_status,
                        plan.loop_count,
                        plan.goal_criteria_json,
                        now,
                    ],
                )?;
                transaction.execute(
                    "DELETE FROM plan_nodes WHERE plan_id = ?1",
                    params![plan.id],
                )?;
                for node in &plan.nodes {
                    transaction.execute(
                        "INSERT INTO plan_nodes(plan_id, node_key, title, kind, status, depends_on_json,
                                                tool_hint, acceptance_json, intent_json, asset_ids_json,
                                                verdict_json, attempts, position)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                        params![
                            plan.id,
                            node.node_key,
                            node.title,
                            node.kind,
                            node.status,
                            serde_json::to_string(&node.depends_on).unwrap_or_else(|_| "[]".into()),
                            node.tool_hint,
                            node.acceptance_json,
                            node.intent_json,
                            serde_json::to_string(&node.asset_ids).unwrap_or_else(|_| "[]".into()),
                            node.verdict_json,
                            node.attempts,
                            node.position,
                        ],
                    )?;
                }
                transaction.commit()?;
                Ok(())
            })
            .await
    }

    /// 更新计划状态 / 修订号。
    pub async fn set_plan_status(&self, plan_id: &str, status: &str, revision: i64) -> Result<()> {
        let plan_id = plan_id.to_string();
        let status = status.to_string();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "UPDATE plans SET status = ?2, revision = ?3 WHERE id = ?1",
                    params![plan_id, status, revision],
                )?;
                Ok(())
            })
            .await
    }

    /// 更新 goal 级状态与重规划轮数。
    pub async fn set_plan_goal(
        &self,
        plan_id: &str,
        goal_status: &str,
        loop_count: i64,
    ) -> Result<()> {
        let plan_id = plan_id.to_string();
        let goal_status = goal_status.to_string();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "UPDATE plans SET goal_status = ?2, loop_count = ?3 WHERE id = ?1",
                    params![plan_id, goal_status, loop_count],
                )?;
                Ok(())
            })
            .await
    }

    /// 追加一条计划修订记录。
    pub async fn add_plan_revision(&self, input: NewPlanRevision) -> Result<()> {
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO plan_revisions(plan_id, revision, loop_count, reason, gaps_json,
                                                changes_json, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        input.plan_id,
                        input.revision,
                        input.loop_count,
                        input.reason,
                        serde_json::to_string(&input.gaps).unwrap_or_else(|_| "[]".into()),
                        input.changes_json,
                        now,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// 某计划的修订历史（按 revision 升序）。
    pub async fn list_plan_revisions(&self, plan_id: &str) -> Result<Vec<PlanRevisionRow>> {
        let plan_id = plan_id.to_string();
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT id, plan_id, revision, loop_count, reason, gaps_json, changes_json, created_at
                     FROM plan_revisions WHERE plan_id = ?1 ORDER BY revision ASC, id ASC",
                )?;
                let rows = statement.query_map(params![plan_id], |row| {
                    let gaps_text: Option<String> = row.get(5)?;
                    Ok(PlanRevisionRow {
                        id: row.get(0)?,
                        plan_id: row.get(1)?,
                        revision: row.get(2)?,
                        loop_count: row.get(3)?,
                        reason: row.get(4)?,
                        gaps: gaps_text
                            .and_then(|text| serde_json::from_str(&text).ok())
                            .unwrap_or_default(),
                        changes_json: row.get(6)?,
                        created_at: row.get(7)?,
                    })
                })?;
                let mut collected = Vec::new();
                for row in rows {
                    collected.push(row?);
                }
                Ok(collected)
            })
            .await
    }

    /// 更新节点状态（可选写 verdict 与 attempts，可选写 started/finished 时间）。
    pub async fn set_node_status(
        &self,
        plan_id: &str,
        node_key: &str,
        status: &str,
        verdict_json: Option<&str>,
        attempts: Option<i64>,
    ) -> Result<()> {
        let plan_id = plan_id.to_string();
        let node_key = node_key.to_string();
        let status = status.to_string();
        let verdict_json = verdict_json.map(str::to_string);
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE plan_nodes SET status = ?3,
                        verdict_json = COALESCE(?4, verdict_json),
                        attempts = COALESCE(?5, attempts),
                        started_at = CASE WHEN ?3 = 'running' AND started_at IS NULL THEN ?6 ELSE started_at END,
                        finished_at = CASE WHEN ?3 IN ('done','failed','skipped','superseded') THEN ?6 ELSE finished_at END
                     WHERE plan_id = ?1 AND node_key = ?2",
                    params![plan_id, node_key, status, verdict_json, attempts, now],
                )?;
                if changed == 0 {
                    return Err(StoreError::Migration(format!(
                        "计划节点不存在: {plan_id}/{node_key}"
                    )));
                }
                Ok(())
            })
            .await
    }

    /// 读回计划与节点状态。
    pub async fn load_plan(&self, plan_id: &str) -> Result<Option<PlanRow>> {
        let plan_id = plan_id.to_string();
        self.db()
            .run(move |conn| load_plan_sync(conn, &plan_id))
            .await
    }

    /// 取某会话最新的计划（含节点与状态）。
    pub async fn latest_plan_for_session(&self, session_id: &str) -> Result<Option<PlanRow>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let plan_id: Option<String> = conn
                    .query_row(
                        "SELECT id FROM plans WHERE session_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
                        params![session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                match plan_id {
                    Some(plan_id) => load_plan_sync(conn, &plan_id),
                    None => Ok(None),
                }
            })
            .await
    }

    /// 取某次运行的计划（恢复用）。
    pub async fn plan_for_run(&self, run_id: &str) -> Result<Option<PlanRow>> {
        let run_id = run_id.to_string();
        self.db()
            .run(move |conn| {
                let plan_id: Option<String> = conn
                    .query_row(
                        "SELECT id FROM plans WHERE run_id = ?1 ORDER BY created_at DESC LIMIT 1",
                        params![run_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                match plan_id {
                    Some(plan_id) => load_plan_sync(conn, &plan_id),
                    None => Ok(None),
                }
            })
            .await
    }

    /// 记一条评估结果。
    pub async fn record_evaluation(&self, input: NewEvaluation) -> Result<()> {
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO evaluations(session_id, run_id, task_id, criterion_id, passed,
                                             evidence_refs_json, reason, source, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        input.session_id,
                        input.run_id,
                        input.task_id,
                        input.criterion_id,
                        i64::from(input.passed),
                        serde_json::to_string(&input.evidence_refs).unwrap_or_else(|_| "[]".into()),
                        input.reason,
                        input.source,
                        now,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// 记一条上下文压缩记录。
    pub async fn record_compaction(&self, input: NewCompaction) -> Result<()> {
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO context_compactions(session_id, run_id, manager, threshold, tokens_before,
                                                     tokens_after, messages_before, messages_after, status,
                                                     reason, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        input.session_id,
                        input.run_id,
                        input.manager,
                        input.threshold,
                        input.tokens_before,
                        input.tokens_after,
                        input.messages_before,
                        input.messages_after,
                        input.status,
                        input.reason,
                        now,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// 写运行检查点。
    pub async fn save_checkpoint(&self, run_id: &str, checkpoint_json: &str) -> Result<()> {
        let run_id = run_id.to_string();
        let checkpoint_json = checkpoint_json.to_string();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "UPDATE runs SET checkpoint_json = ?2 WHERE id = ?1",
                    params![run_id, checkpoint_json],
                )?;
                Ok(())
            })
            .await
    }

    /// 读会话最近一次运行的检查点（恢复用）。
    pub async fn latest_checkpoint(&self, session_id: &str) -> Result<Option<String>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let checkpoint: Option<Option<String>> = conn
                    .query_row(
                        "SELECT checkpoint_json FROM runs
                         WHERE session_id = ?1 AND checkpoint_json IS NOT NULL
                         ORDER BY started_at DESC LIMIT 1",
                        params![session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                Ok(checkpoint.flatten())
            })
            .await
    }

    /// 某会话的评估历史（新的在前）。
    pub async fn evaluations_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<serde_json::Value>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT id, task_id, criterion_id, passed, evidence_refs_json, reason, source, created_at
                     FROM evaluations WHERE session_id = ?1 ORDER BY id DESC",
                )?;
                let rows = statement.query_map(params![session_id], |row| {
                    Ok(serde_json::json!({
                        "id": row.get::<_, i64>(0)?,
                        "task_id": row.get::<_, Option<String>>(1)?,
                        "criterion_id": row.get::<_, Option<String>>(2)?,
                        "passed": row.get::<_, i64>(3)? != 0,
                        "evidence_refs": row.get::<_, Option<String>>(4)?
                            .and_then(|text| serde_json::from_str::<Vec<String>>(&text).ok())
                            .unwrap_or_default(),
                        "reason": row.get::<_, Option<String>>(5)?,
                        "source": row.get::<_, String>(6)?,
                        "created_at": row.get::<_, String>(7)?,
                    }))
                })?;
                let mut collected = Vec::new();
                for row in rows {
                    collected.push(row?);
                }
                Ok(collected)
            })
            .await
    }

    /// 某会话的压缩历史（新的在前）。
    pub async fn compactions_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<serde_json::Value>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT id, manager, threshold, tokens_before, tokens_after, messages_before,
                            messages_after, status, reason, created_at
                     FROM context_compactions WHERE session_id = ?1 ORDER BY id DESC",
                )?;
                let rows = statement.query_map(params![session_id], |row| {
                    Ok(serde_json::json!({
                        "id": row.get::<_, i64>(0)?,
                        "manager": row.get::<_, String>(1)?,
                        "threshold": row.get::<_, i64>(2)?,
                        "tokens_before": row.get::<_, Option<i64>>(3)?,
                        "tokens_after": row.get::<_, Option<i64>>(4)?,
                        "messages_before": row.get::<_, Option<i64>>(5)?,
                        "messages_after": row.get::<_, Option<i64>>(6)?,
                        "status": row.get::<_, String>(7)?,
                        "reason": row.get::<_, Option<String>>(8)?,
                        "created_at": row.get::<_, String>(9)?,
                    }))
                })?;
                let mut collected = Vec::new();
                for row in rows {
                    collected.push(row?);
                }
                Ok(collected)
            })
            .await
    }
}

fn load_plan_sync(conn: &rusqlite::Connection, plan_id: &str) -> Result<Option<PlanRow>> {
    let plan = conn
        .query_row(
            "SELECT id, session_id, run_id, objective, revision, status, analysis_json,
                    scope_snapshot_json, goal_status, loop_count, goal_criteria_json, created_at
             FROM plans WHERE id = ?1",
            params![plan_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, i64>(9)?,
                    row.get::<_, Option<String>>(10)?,
                    row.get::<_, String>(11)?,
                ))
            },
        )
        .optional()?;
    let Some((
        id,
        session_id,
        run_id,
        objective,
        revision,
        status,
        analysis,
        scope_snapshot_json,
        goal_status,
        loop_count,
        goal_criteria_json,
        created_at,
    )) = plan
    else {
        return Ok(None);
    };

    let mut statement = conn.prepare(
        "SELECT node_key, title, kind, status, depends_on_json, tool_hint, acceptance_json,
                intent_json, asset_ids_json, verdict_json, attempts, position
         FROM plan_nodes WHERE plan_id = ?1 ORDER BY position ASC, id ASC",
    )?;
    let rows = statement.query_map(params![plan_id], |row| {
        let depends_text: Option<String> = row.get(4)?;
        let asset_ids_text: Option<String> = row.get(8)?;
        Ok(PlanNodeRow {
            node_key: row.get(0)?,
            title: row.get(1)?,
            kind: row.get(2)?,
            status: row.get(3)?,
            depends_on: depends_text
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default(),
            tool_hint: row.get(5)?,
            acceptance_json: row.get(6)?,
            intent_json: row.get(7)?,
            asset_ids: asset_ids_text
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default(),
            verdict_json: row.get(9)?,
            attempts: row.get(10)?,
            position: row.get(11)?,
        })
    })?;
    let mut nodes = Vec::new();
    for row in rows {
        nodes.push(row?);
    }

    Ok(Some(PlanRow {
        id,
        session_id,
        run_id,
        objective,
        revision,
        status,
        analysis,
        scope_snapshot_json,
        goal_status,
        loop_count,
        goal_criteria_json,
        created_at,
        nodes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::migrations;

    fn store() -> SqliteStore {
        let db = Db::open_in_memory().unwrap();
        db.run_sync(|conn| {
            migrations::apply(conn)?;
            Ok(())
        })
        .unwrap();
        SqliteStore::new(db)
    }

    fn plan() -> NewPlan {
        NewPlan {
            id: "p_1".into(),
            session_id: "s_1".into(),
            run_id: "r_1".into(),
            objective: "加 /health".into(),
            revision: 0,
            status: "active".into(),
            analysis: Some("先看路由".into()),
            scope_snapshot_json: None,
            goal_status: Some("pending".into()),
            loop_count: 0,
            goal_criteria_json: Some(r#"["目标：加 /health"]"#.into()),
            nodes: vec![
                NewPlanNode {
                    node_key: "T1".into(),
                    title: "看路由".into(),
                    kind: "work".into(),
                    status: "ready".into(),
                    depends_on: vec![],
                    tool_hint: Some("read".into()),
                    acceptance_json: None,
                    intent_json: None,
                    asset_ids: vec![],
                    verdict_json: None,
                    attempts: 0,
                    position: 0,
                },
                NewPlanNode {
                    node_key: "C1".into(),
                    title: "验收".into(),
                    kind: "check".into(),
                    status: "pending".into(),
                    depends_on: vec!["T1".into()],
                    tool_hint: None,
                    acceptance_json: Some(r#"{"kind":"command","command":"true"}"#.into()),
                    intent_json: None,
                    asset_ids: vec![],
                    verdict_json: None,
                    attempts: 0,
                    position: 1,
                },
            ],
        }
    }

    #[tokio::test]
    async fn plan_and_nodes_round_trip() {
        let store = store();
        store.save_plan(plan()).await.unwrap();
        let loaded = store.load_plan("p_1").await.unwrap().unwrap();
        assert_eq!(loaded.objective, "加 /health");
        assert_eq!(loaded.nodes.len(), 2);
        assert_eq!(loaded.nodes[0].node_key, "T1");
        assert_eq!(loaded.nodes[0].tool_hint.as_deref(), Some("read"));
        assert_eq!(loaded.nodes[1].depends_on, vec!["T1".to_string()]);
        assert!(
            loaded.nodes[1]
                .acceptance_json
                .as_deref()
                .unwrap()
                .contains("command")
        );
        assert_eq!(loaded.nodes[0].attempts, 0);
        assert!(store.load_plan("p_missing").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn node_status_transitions_record_verdict_attempts_and_times() {
        let store = store();
        store.save_plan(plan()).await.unwrap();
        store
            .set_node_status("p_1", "T1", "running", None, Some(1))
            .await
            .unwrap();
        store
            .set_node_status(
                "p_1",
                "T1",
                "done",
                Some(r#"{"passed":true,"reason":"ok"}"#),
                Some(1),
            )
            .await
            .unwrap();
        let loaded = store.load_plan("p_1").await.unwrap().unwrap();
        let node = &loaded.nodes[0];
        assert_eq!(node.status, "done");
        assert_eq!(node.attempts, 1);
        assert!(
            node.verdict_json
                .as_deref()
                .unwrap()
                .contains("\"passed\":true")
        );

        // 不存在的节点报错
        let error = store
            .set_node_status("p_1", "nope", "done", None, None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("计划节点不存在"), "{error}");
    }

    #[tokio::test]
    async fn save_plan_again_replaces_nodes_and_keeps_status() {
        let store = store();
        store.save_plan(plan()).await.unwrap();
        store
            .set_node_status("p_1", "T1", "done", None, Some(1))
            .await
            .unwrap();
        let mut revised = plan();
        revised.revision = 1;
        revised.nodes.truncate(1);
        revised.nodes[0].status = "pending".into();
        store.save_plan(revised).await.unwrap();

        let loaded = store.load_plan("p_1").await.unwrap().unwrap();
        assert_eq!(loaded.revision, 1);
        assert_eq!(loaded.nodes.len(), 1, "节点集应被替换");
        assert_eq!(loaded.nodes[0].status, "pending");
    }

    #[tokio::test]
    async fn plan_for_run_finds_the_plan() {
        let store = store();
        store.save_plan(plan()).await.unwrap();
        let found = store.plan_for_run("r_1").await.unwrap().unwrap();
        assert_eq!(found.id, "p_1");
        assert!(store.plan_for_run("r_missing").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn plan_intent_anchors_and_scope_snapshot_round_trip() {
        let store = store();
        let mut input = plan();
        input.scope_snapshot_json = Some(r#"{"entries":["example.com"],"mode":"approval"}"#.into());
        input.nodes[0].intent_json =
            Some(r#"{"hypothesis":"存在未授权访问","vuln_class":"idor","verify_method":"对比三视角响应"}"#.into());
        input.nodes[0].asset_ids = vec!["asset_1".into(), "asset_2".into()];
        store.save_plan(input).await.unwrap();

        let loaded = store.load_plan("p_1").await.unwrap().unwrap();
        assert_eq!(
            loaded.scope_snapshot_json.as_deref(),
            Some(r#"{"entries":["example.com"],"mode":"approval"}"#)
        );
        assert!(
            loaded.nodes[0]
                .intent_json
                .as_deref()
                .unwrap()
                .contains("idor")
        );
        assert_eq!(
            loaded.nodes[0].asset_ids,
            vec!["asset_1".to_string(), "asset_2".to_string()]
        );
        assert!(loaded.nodes[1].asset_ids.is_empty());
        assert!(loaded.nodes[1].intent_json.is_none());
    }

    #[tokio::test]
    async fn plan_goal_fields_and_revisions_round_trip() {
        let store = store();
        store.save_plan(plan()).await.unwrap();
        store
            .set_plan_goal("p_1", "unmet", 1)
            .await
            .unwrap();
        store
            .add_plan_revision(NewPlanRevision {
                plan_id: "p_1".into(),
                revision: 1,
                loop_count: 1,
                reason: "C1 验收命令写错".into(),
                gaps: vec!["节点 C1 失败".into(), "未覆盖资产 asset_1".into()],
                changes_json: Some(r#"{"added":["C2"],"dropped":["C1"],"modified":[]}"#.into()),
            })
            .await
            .unwrap();
        let loaded = store.load_plan("p_1").await.unwrap().unwrap();
        assert_eq!(loaded.goal_status.as_deref(), Some("unmet"));
        assert_eq!(loaded.loop_count, 1);
        assert!(loaded.goal_criteria_json.as_deref().unwrap().contains("/health"));

        let revisions = store.list_plan_revisions("p_1").await.unwrap();
        assert_eq!(revisions.len(), 1);
        assert_eq!(revisions[0].revision, 1);
        assert_eq!(revisions[0].reason, "C1 验收命令写错");
        assert_eq!(revisions[0].gaps, vec!["节点 C1 失败", "未覆盖资产 asset_1"]);
        assert!(revisions[0].changes_json.as_deref().unwrap().contains("C2"));
        assert!(store.list_plan_revisions("p_missing").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn save_plan_preserves_verdict_and_attempts_when_provided() {
        let store = store();
        let mut input = plan();
        input.revision = 1;
        input.loop_count = 1;
        input.nodes[0].status = "done".into();
        input.nodes[0].verdict_json = Some(r#"{"passed":true,"reason":"ok"}"#.into());
        input.nodes[0].attempts = 2;
        input.nodes[1].status = "superseded".into();
        store.save_plan(input).await.unwrap();

        let loaded = store.load_plan("p_1").await.unwrap().unwrap();
        assert_eq!(loaded.revision, 1);
        assert_eq!(loaded.loop_count, 1);
        assert_eq!(loaded.nodes[0].status, "done");
        assert_eq!(loaded.nodes[0].attempts, 2);
        assert!(loaded.nodes[0].verdict_json.as_deref().unwrap().contains("\"passed\":true"));
        assert_eq!(loaded.nodes[1].status, "superseded");
    }

    #[tokio::test]
    async fn evaluations_and_compactions_are_recorded() {
        let store = store();
        store
            .record_evaluation(NewEvaluation {
                session_id: "s_1".into(),
                run_id: Some("r_1".into()),
                task_id: Some("C1".into()),
                criterion_id: Some("C1".into()),
                passed: true,
                evidence_refs: vec!["ev_1".into()],
                reason: "退出码符合".into(),
                source: "deterministic".into(),
            })
            .await
            .unwrap();
        let evaluations = store.evaluations_for_session("s_1").await.unwrap();
        assert_eq!(evaluations.len(), 1);
        assert_eq!(evaluations[0]["passed"], true);
        assert_eq!(evaluations[0]["evidence_refs"][0], "ev_1");
        assert_eq!(evaluations[0]["source"], "deterministic");

        store
            .record_compaction(NewCompaction {
                session_id: "s_1".into(),
                run_id: Some("r_1".into()),
                manager: "execution".into(),
                threshold: 25_600,
                tokens_before: Some(30_000),
                tokens_after: Some(8_000),
                messages_before: Some(30),
                messages_after: Some(6),
                status: "done".into(),
                reason: None,
            })
            .await
            .unwrap();
        let compactions = store.compactions_for_session("s_1").await.unwrap();
        assert_eq!(compactions.len(), 1);
        assert_eq!(compactions[0]["manager"], "execution");
        assert_eq!(compactions[0]["threshold"], 25_600);
        assert!(compactions[0]["tokens_after"].as_i64().unwrap() < 30_000);
    }

    #[tokio::test]
    async fn checkpoints_are_saved_and_the_latest_is_returned() {
        let store = store();
        store.create_session("s_1", None, None).await.unwrap();
        let run = store.create_run("s_1", "goal").await.unwrap().unwrap();
        assert!(store.latest_checkpoint("s_1").await.unwrap().is_none());

        store
            .save_checkpoint(&run.id, r#"{"completed":["T1"],"current":"T2"}"#)
            .await
            .unwrap();
        let checkpoint = store.latest_checkpoint("s_1").await.unwrap().unwrap();
        assert!(checkpoint.contains("\"current\":\"T2\""));
        assert!(
            store
                .latest_checkpoint("s_missing")
                .await
                .unwrap()
                .is_none()
        );
    }
}
