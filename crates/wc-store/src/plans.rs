//! 计划、节点、压缩记录与运行检查点的仓储（M3）。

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
    pub nodes: Vec<NewPlanNode>,
}

/// 待落库的计划节点。
#[derive(Debug, Clone)]
pub struct NewPlanNode {
    pub node_key: String,
    pub title: String,
    pub status: String,
    pub depends_on: Vec<String>,
    pub tool_hint: Option<String>,
    /// 攻击意图（JSON：`AttackIntent`）；通用工程节点为 `None`。
    pub intent_json: Option<String>,
    /// 锚定的资产 id 列表（规划时已校验存在且在当前授权范围内）。
    pub asset_ids: Vec<String>,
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
    pub created_at: String,
    pub nodes: Vec<PlanNodeRow>,
}

/// 计划节点行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanNodeRow {
    pub node_key: String,
    pub title: String,
    pub status: String,
    pub depends_on: Vec<String>,
    pub tool_hint: Option<String>,
    pub intent_json: Option<String>,
    pub asset_ids: Vec<String>,
    pub attempts: i64,
    pub position: i64,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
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
    /// 保存计划及其节点（同 id 增量 upsert；保留未变节点的 `started_at` / `finished_at`）。
    pub async fn save_plan(&self, plan: NewPlan) -> Result<()> {
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                transaction.execute(
                    "INSERT INTO plans(id, session_id, run_id, objective, revision, status, analysis_json, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(id) DO UPDATE SET
                         objective = excluded.objective,
                         revision = excluded.revision,
                         status = excluded.status,
                         analysis_json = excluded.analysis_json",
                    params![
                        plan.id,
                        plan.session_id,
                        plan.run_id,
                        plan.objective,
                        plan.revision,
                        plan.status,
                        plan.analysis,
                        now,
                    ],
                )?;
                for node in &plan.nodes {
                    transaction.execute(
                        "INSERT INTO plan_nodes(plan_id, node_key, title, status, depends_on_json,
                                                tool_hint, intent_json, asset_ids_json, attempts, position)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                         ON CONFLICT(plan_id, node_key) DO UPDATE SET
                             title = excluded.title,
                             status = excluded.status,
                             depends_on_json = excluded.depends_on_json,
                             tool_hint = excluded.tool_hint,
                             intent_json = excluded.intent_json,
                             asset_ids_json = excluded.asset_ids_json,
                             attempts = excluded.attempts,
                             position = excluded.position",
                        params![
                            plan.id,
                            node.node_key,
                            node.title,
                            node.status,
                            serde_json::to_string(&node.depends_on).unwrap_or_else(|_| "[]".into()),
                            node.tool_hint,
                            node.intent_json,
                            serde_json::to_string(&node.asset_ids).unwrap_or_else(|_| "[]".into()),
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

    /// 更新节点状态（可选写 attempts 与 started/finished 时间）。
    ///
    /// - 进入 `running` 时写 `started_at`（已有则保留）；
    /// - 进入终态（`done`/`failed`/`skipped`）写 `finished_at`；回到 `pending`/`running` 清空 `finished_at`；
    /// - 节点不存在返回 [`StoreError::NotFound`]。
    pub async fn set_node_status(
        &self,
        plan_id: &str,
        node_key: &str,
        status: &str,
        attempts: Option<i64>,
    ) -> Result<()> {
        let plan_id = plan_id.to_string();
        let node_key = node_key.to_string();
        let status = status.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE plan_nodes SET status = ?3,
                        attempts = COALESCE(?4, attempts),
                        started_at = CASE WHEN ?3 IN ('running','done','failed','skipped') AND started_at IS NULL THEN ?5 ELSE started_at END,
                        finished_at = CASE WHEN ?3 IN ('done','failed','skipped') THEN ?5 ELSE NULL END
                     WHERE plan_id = ?1 AND node_key = ?2",
                    params![plan_id, node_key, status, attempts, now],
                )?;
                if changed == 0 {
                    return Err(StoreError::NotFound(format!(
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

    /// 取某会话最新的计划（含节点与状态）。按插入序（`rowid`）取最新，避免同毫秒 ULID 随机尾乱序。
    pub async fn latest_plan_for_session(&self, session_id: &str) -> Result<Option<PlanRow>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let plan_id: Option<String> = conn
                    .query_row(
                        "SELECT id FROM plans WHERE session_id = ?1 ORDER BY rowid DESC LIMIT 1",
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
                        "SELECT id FROM plans WHERE run_id = ?1 ORDER BY rowid DESC LIMIT 1",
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

    /// 运行属于某会话或其后代会话树内的判断（恢复计划归属校验）。
    pub async fn session_in_tree(&self, root: &str, candidate: &str) -> Result<bool> {
        let root = root.to_string();
        let candidate = candidate.to_string();
        self.db()
            .run(move |conn| {
                let found: Option<i64> = conn
                    .query_row(
                        "WITH RECURSIVE tree(id) AS (
                             SELECT id FROM sessions WHERE id = ?1
                             UNION ALL
                             SELECT s.id FROM sessions s JOIN tree t ON s.parent_session_id = t.id
                         )
                         SELECT 1 FROM tree WHERE id = ?2 LIMIT 1",
                        params![root, candidate],
                        |row| row.get(0),
                    )
                    .optional()?;
                Ok(found.is_some())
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
                         ORDER BY started_at DESC, rowid DESC LIMIT 1",
                        params![session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                Ok(checkpoint.flatten())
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
            "SELECT id, session_id, run_id, objective, revision, status, analysis_json, created_at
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
                    row.get::<_, String>(7)?,
                ))
            },
        )
        .optional()?;
    let Some((id, session_id, run_id, objective, revision, status, analysis, created_at)) = plan
    else {
        return Ok(None);
    };

    let mut statement = conn.prepare(
        "SELECT node_key, title, status, depends_on_json, tool_hint, intent_json, asset_ids_json,
                attempts, position, started_at, finished_at
         FROM plan_nodes WHERE plan_id = ?1 ORDER BY position ASC, id ASC",
    )?;
    let rows = statement.query_map(params![plan_id], |row| {
        let depends_text: Option<String> = row.get(3)?;
        let asset_ids_text: Option<String> = row.get(6)?;
        Ok(PlanNodeRow {
            node_key: row.get(0)?,
            title: row.get(1)?,
            status: row.get(2)?,
            depends_on: depends_text
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default(),
            tool_hint: row.get(4)?,
            intent_json: row.get(5)?,
            asset_ids: asset_ids_text
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default(),
            attempts: row.get(7)?,
            position: row.get(8)?,
            started_at: row.get(9)?,
            finished_at: row.get(10)?,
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

    async fn seed_session(store: &SqliteStore, id: &str) {
        let (id, id2) = (id.to_string(), id.to_string());
        store
            .db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO sessions(id, title, status, created_at, updated_at) VALUES (?1, 't', 'active', '2026-01-01', '2026-01-01')",
                    params![id],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let _ = id2;
    }

    fn plan(id: &str, session: &str, run: &str) -> NewPlan {
        NewPlan {
            id: id.into(),
            session_id: session.into(),
            run_id: run.into(),
            objective: "加 /health".into(),
            revision: 0,
            status: "active".into(),
            analysis: Some("先看路由".into()),
            nodes: vec![
                NewPlanNode {
                    node_key: "T1".into(),
                    title: "看路由".into(),
                    status: "pending".into(),
                    depends_on: vec![],
                    tool_hint: None,
                    intent_json: None,
                    asset_ids: vec![],
                    attempts: 0,
                    position: 0,
                },
                NewPlanNode {
                    node_key: "T2".into(),
                    title: "改路由".into(),
                    status: "pending".into(),
                    depends_on: vec!["T1".into()],
                    tool_hint: Some("edit".into()),
                    intent_json: None,
                    asset_ids: vec![],
                    attempts: 0,
                    position: 1,
                },
            ],
        }
    }

    #[tokio::test]
    async fn save_and_load_round_trips() {
        let store = store();
        seed_session(&store, "s_1").await;
        store.save_plan(plan("p_1", "s_1", "r_1")).await.unwrap();
        let loaded = store.load_plan("p_1").await.unwrap().unwrap();
        assert_eq!(loaded.objective, "加 /health");
        assert_eq!(loaded.nodes.len(), 2);
        assert_eq!(loaded.nodes[1].depends_on, vec!["T1".to_string()]);
        assert_eq!(loaded.nodes[1].tool_hint.as_deref(), Some("edit"));
    }

    #[tokio::test]
    async fn resaving_plan_keeps_started_and_finished_timestamps() {
        let store = store();
        seed_session(&store, "s_1").await;
        store.save_plan(plan("p_1", "s_1", "r_1")).await.unwrap();
        store
            .set_node_status("p_1", "T1", "done", Some(1))
            .await
            .unwrap();
        let loaded = store.load_plan("p_1").await.unwrap().unwrap();
        let started = loaded.nodes[0].started_at.clone();
        let finished = loaded.nodes[0].finished_at.clone();
        assert!(started.is_some(), "done 节点应有 started_at");
        assert!(finished.is_some(), "done 节点应有 finished_at");

        let mut again = plan("p_1", "s_1", "r_1");
        again.nodes[0].status = "done".into();
        again.objective = "新目标".into();
        store.save_plan(again).await.unwrap();
        let loaded = store.load_plan("p_1").await.unwrap().unwrap();
        assert_eq!(loaded.objective, "新目标");
        assert_eq!(loaded.nodes[0].started_at, started, "重存不应抹 started_at");
        assert_eq!(loaded.nodes[0].finished_at, finished, "重存不应抹 finished_at");
    }

    #[tokio::test]
    async fn retry_clears_finished_at_and_missing_node_is_not_found() {
        let store = store();
        seed_session(&store, "s_1").await;
        store.save_plan(plan("p_1", "s_1", "r_1")).await.unwrap();
        store
            .set_node_status("p_1", "T1", "done", Some(1))
            .await
            .unwrap();
        store
            .set_node_status("p_1", "T1", "running", Some(2))
            .await
            .unwrap();
        let loaded = store.load_plan("p_1").await.unwrap().unwrap();
        assert!(loaded.nodes[0].finished_at.is_none(), "回到 running 应清空 finished_at");
        assert_eq!(loaded.nodes[0].attempts, 2);
        let error = store
            .set_node_status("p_1", "ghost", "done", None)
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::NotFound(_)), "{error:?}");
    }

    #[tokio::test]
    async fn latest_plan_uses_insertion_order() {
        let store = store();
        seed_session(&store, "s_1").await;
        store.save_plan(plan("p_a", "s_1", "r_1")).await.unwrap();
        store.save_plan(plan("p_b", "s_1", "r_2")).await.unwrap();
        // 模拟同毫秒时间戳：按 rowid 仍取后插入的 p_b
        let latest = store.latest_plan_for_session("s_1").await.unwrap().unwrap();
        assert_eq!(latest.id, "p_b");
        let for_run = store.plan_for_run("r_2").await.unwrap().unwrap();
        assert_eq!(for_run.id, "p_b");
    }

    #[tokio::test]
    async fn checkpoint_and_compaction_history() {
        let store = store();
        seed_session(&store, "s_1").await;
        store
            .db()
            .run(|conn| {
                conn.execute(
                    "INSERT INTO runs(id, session_id, goal, status, started_at) VALUES ('r_1','s_1','g','running','2026-01-01')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        assert!(store.latest_checkpoint("s_1").await.unwrap().is_none());
        store.save_checkpoint("r_1", "{\"turns\":2}").await.unwrap();
        assert_eq!(
            store.latest_checkpoint("s_1").await.unwrap().as_deref(),
            Some("{\"turns\":2}")
        );
        assert!(store.latest_checkpoint("s_missing").await.unwrap().is_none());
        store
            .record_compaction(NewCompaction {
                session_id: "s_1".into(),
                run_id: Some("r_1".into()),
                manager: "execution".into(),
                threshold: 100,
                tokens_before: Some(120),
                tokens_after: Some(60),
                messages_before: Some(10),
                messages_after: Some(6),
                status: "done".into(),
                reason: None,
            })
            .await
            .unwrap();
        let list = store.compactions_for_session("s_1").await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["manager"], "execution");
    }
}
