//! 会话、运行、消息、工具调用与输入队列的 SQLite 仓储（M1 需要的部分）。
//!
//! 说明：`messages.channel_seq` 与 `channel_messages.seq` 共用 `sessions.next_seq`
//! 这一个序号空间（§3.5）；消息行占号但不进通道表，所以通道 seq 允许出现空洞，
//! 消费方按 `seq > cursor` 读取不受影响。

use rusqlite::{Connection, OptionalExtension, params};

use wc_core::Channel;
use wc_core::NewChannelMessage;

use crate::store_channel::SqliteStore;
use crate::{Result, StoreError};

/// 会话行。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionRow {
    pub id: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    pub active_run_id: Option<String>,
    /// 项目目录是否已信任（`sessions.cwd_trusted`，§5.1 信任门）。
    #[serde(default)]
    pub cwd_trusted: bool,
    /// 子代理会话的父会话 id（普通会话为 None）。
    #[serde(default)]
    pub parent_session_id: Option<String>,
    /// `chat` / `subagent`。
    #[serde(default = "default_session_kind")]
    pub kind: String,
    /// 子代理角色（仅 `kind='subagent'`）。
    #[serde(default)]
    pub subagent_role: Option<String>,
}

fn default_session_kind() -> String {
    "chat".to_string()
}

/// 运行行。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RunRow {
    pub id: String,
    pub session_id: String,
    pub goal: String,
    pub status: String,
    pub error: Option<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub spent_tokens: i64,
    pub spent_turns: i64,
}

/// 消息行。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MessageRow {
    pub id: i64,
    pub session_id: String,
    pub run_id: Option<String>,
    pub channel_seq: i64,
    pub role: String,
    pub content_json: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub agent_role: Option<String>,
    pub created_at: String,
}

/// 工具调用记录行。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolCallRow {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub tool_name: String,
    pub args_json: String,
    pub risk: String,
    pub status: String,
    pub duration_ms: Option<i64>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
}

/// 排队中的用户输入（steer / followup）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct QueuedInput {
    pub id: i64,
    pub kind: String,
    pub content_json: String,
}

/// 运行终态集合（进入这些状态时释放 `sessions.active_run_id`）。
pub const TERMINAL_RUN_STATUSES: &[&str] = &[
    "completed",
    "failed",
    "cancelled",
    "budget_exhausted",
    "interrupted",
    "paused",
];

impl SqliteStore {
    // ---------- 会话 ----------

    /// 会话列表（最近更新的在前）。
    pub async fn list_sessions(&self, limit: usize) -> Result<Vec<SessionRow>> {
        let limit = limit.clamp(1, 200) as i64;
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT id, title, cwd, status, created_at, updated_at, active_run_id, cwd_trusted, parent_session_id, kind, subagent_role
                     FROM sessions WHERE kind = 'chat' ORDER BY updated_at DESC, id DESC LIMIT ?1",
                )?;
                let rows = statement.query_map(params![limit], row_to_session)?;
                let mut sessions = Vec::new();
                for row in rows {
                    sessions.push(row?);
                }
                Ok(sessions)
            })
            .await
    }

    /// 取一个会话。
    pub async fn get_session(&self, id: &str) -> Result<Option<SessionRow>> {
        let id = id.to_string();
        self.db().run(move |conn| get_session_sync(conn, &id)).await
    }

    /// 重命名会话；返回是否命中。
    pub async fn rename_session(&self, id: &str, title: &str) -> Result<bool> {
        let id = id.to_string();
        let title = title.trim().to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE sessions SET title = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, title, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// 更新会话工作目录（`None` = 清空，回退默认）。
    pub async fn update_session_cwd(&self, id: &str, cwd: Option<&str>) -> Result<bool> {
        let id = id.to_string();
        let cwd = cwd.map(str::to_string);
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE sessions SET cwd = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, cwd, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// 删除会话及其从属行（消息、通道、游标、运行、工具调用、队列）。
    /// 会话级目标范围覆盖（JSON 数组字符串）；`None` 清空 = 继承全局设置。
    pub async fn set_session_target_scope(&self, id: &str, scope: Option<&str>) -> Result<bool> {
        let id = id.to_string();
        let scope = scope.map(str::to_string);
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE sessions SET target_scope = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, scope, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// 读取会话级目标范围覆盖（NULL/无会话 → `None`）。
    pub async fn get_session_target_scope(&self, id: &str) -> Result<Option<String>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare("SELECT target_scope FROM sessions WHERE id = ?1")?;
                let mut rows =
                    stmt.query_map(params![id], |row| row.get::<_, Option<String>>(0))?;
                Ok(rows.next().transpose()?.flatten())
            })
            .await
    }

    pub async fn delete_session(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let transaction =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                for table in [
                    "channel_messages",
                    "channel_cursors",
                    "messages",
                    "tool_calls",
                    "run_queue",
                    "runs",
                    "evaluations",
                    "context_compactions",
                    "questions",
                    "attachments",
                    "session_role_bindings",
                ] {
                    transaction.execute(
                        &format!("DELETE FROM {table} WHERE session_id = ?1"),
                        params![id],
                    )?;
                }
                // 计划：plan_nodes 引用 plans(id)，先删节点再删计划
                transaction.execute(
                    "DELETE FROM plan_nodes WHERE plan_id IN (SELECT id FROM plans WHERE session_id = ?1)",
                    params![id],
                )?;
                transaction.execute("DELETE FROM plans WHERE session_id = ?1", params![id])?;
                // 记忆：只删本会话的 L1 摘要（L2 日摘要 / L3 长期记忆保留）
                transaction.execute(
                    "DELETE FROM memory_entries WHERE scope = 'session' AND session_id = ?1",
                    params![id],
                )?;
                // 证据：引用计数递减（行与文件留给 `wind-chalk gc` 按保留期回收）
                transaction.execute(
                    "UPDATE evidence SET ref_count = MAX(ref_count - 1, 0) WHERE session_id = ?1",
                    params![id],
                )?;
                // 子代理：连同子会话一起清理（子会话存消息/通道/运行/审批等）。
                let mut targets: Vec<String> = vec![id.clone()];
                {
                    let mut stmt = transaction.prepare(
                        "SELECT id FROM sessions WHERE parent_session_id = ?1",
                    )?;
                    let child_ids = stmt
                        .query_map(params![id], |row| row.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    targets.extend(child_ids);
                }
                transaction.execute(
                    "DELETE FROM subagents WHERE root_session_id = ?1",
                    params![id],
                )?;
                for target in &targets {
                    transaction.execute(
                        "DELETE FROM subagents WHERE child_session_id = ?1",
                        params![target],
                    )?;
                    for table in [
                        "channel_messages",
                        "channel_cursors",
                        "messages",
                        "tool_calls",
                        "run_queue",
                        "runs",
                        "evaluations",
                        "context_compactions",
                        "questions",
                        "approvals",
                        "approval_grants",
                        "attachments",
                        "session_role_bindings",
                    ] {
                        transaction.execute(
                            &format!("DELETE FROM {table} WHERE session_id = ?1"),
                            params![target],
                        )?;
                    }
                    transaction.execute(
                        "DELETE FROM plan_nodes WHERE plan_id IN (SELECT id FROM plans WHERE session_id = ?1)",
                        params![target],
                    )?;
                    transaction.execute(
                        "DELETE FROM plans WHERE session_id = ?1",
                        params![target],
                    )?;
                    transaction.execute(
                        "DELETE FROM memory_entries WHERE scope = 'session' AND session_id = ?1",
                        params![target],
                    )?;
                    transaction.execute(
                        "UPDATE evidence SET ref_count = MAX(ref_count - 1, 0) WHERE session_id = ?1",
                        params![target],
                    )?;
                    transaction.execute(
                        "DELETE FROM sessions WHERE id = ?1 AND kind = 'subagent'",
                        params![target],
                    )?;
                }
                // 根会话自己的白板/情报一起删掉
                transaction.execute(
                    "DELETE FROM board_tasks WHERE session_id = ?1",
                    params![id],
                )?;
                transaction.execute(
                    "DELETE FROM board_findings WHERE session_id = ?1",
                    params![id],
                )?;
                let changed =
                    transaction.execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
                transaction.commit()?;
                Ok(changed > 0)
            })
            .await
    }

    // ---------- 运行 ----------

    /// 新建运行，并把会话的 `active_run_id` 指过去（会话互斥，§3.4）。
    ///
    /// 若会话已有活动运行（`active_run_id` 非空且指向非终态运行）则返回 `None`。
    pub async fn create_run(&self, session_id: &str, goal: &str) -> Result<Option<RunRow>> {
        let session_id = session_id.to_string();
        let goal = goal.to_string();
        let id = wc_core::ids::new_id("r");
        self.db()
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                let active: Option<Option<String>> = transaction
                    .query_row(
                        "SELECT active_run_id FROM sessions WHERE id = ?1",
                        params![session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(active) = active else {
                    return Err(StoreError::SessionNotFound(session_id));
                };
                if active.as_deref().is_some_and(|run_id| !run_id.is_empty()) {
                    return Ok(None);
                }
                let now = wc_core::clock::now_rfc3339();
                transaction.execute(
                    "INSERT INTO runs(id, session_id, goal, status, started_at)
                     VALUES (?1, ?2, ?3, 'running', ?4)",
                    params![id, session_id, goal, now],
                )?;
                transaction.execute(
                    "UPDATE sessions SET active_run_id = ?2, updated_at = ?3, status = 'active' WHERE id = ?1",
                    params![session_id, id, now],
                )?;
                transaction.execute(
                    "UPDATE messages SET run_id = ?2 WHERE session_id = ?1 AND run_id IS NULL",
                    params![session_id, id],
                )?;
                transaction.commit()?;
                Ok(Some(RunRow {
                    id,
                    session_id,
                    goal,
                    status: "running".into(),
                    error: None,
                    started_at: now,
                    ended_at: None,
                    spent_tokens: 0,
                    spent_turns: 0,
                }))
            })
            .await
    }

    /// 更新运行状态；进入终态时释放会话的 `active_run_id`。
    pub async fn set_run_status(
        &self,
        run_id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<()> {
        let run_id = run_id.to_string();
        let status = status.to_string();
        let error = error.map(str::to_string);
        let now = wc_core::clock::now_rfc3339();
        let terminal = TERMINAL_RUN_STATUSES.contains(&status.as_str());
        self.db()
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                let session_id: Option<String> = transaction
                    .query_row(
                        "SELECT session_id FROM runs WHERE id = ?1",
                        params![run_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(session_id) = session_id else {
                    return Err(StoreError::SessionNotFound(format!("run {run_id}")));
                };
                transaction.execute(
                    "UPDATE runs SET status = ?2, error = ?3, ended_at = CASE WHEN ?4 THEN ?5 ELSE ended_at END
                     WHERE id = ?1",
                    params![run_id, status, error, i64::from(terminal), now],
                )?;
                if terminal {
                    transaction.execute(
                        "UPDATE sessions SET active_run_id = NULL, updated_at = ?2
                         WHERE id = ?1 AND active_run_id = ?3",
                        params![session_id, now, run_id],
                    )?;
                }
                transaction.commit()?;
                Ok(())
            })
            .await
    }

    /// 取一个运行。
    pub async fn get_run(&self, run_id: &str) -> Result<Option<RunRow>> {
        let run_id = run_id.to_string();
        self.db()
            .run(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT id, session_id, goal, status, error, started_at, ended_at,
                                spent_tokens, spent_turns
                         FROM runs WHERE id = ?1",
                        params![run_id],
                        |row| {
                            Ok(RunRow {
                                id: row.get(0)?,
                                session_id: row.get(1)?,
                                goal: row.get(2)?,
                                status: row.get(3)?,
                                error: row.get(4)?,
                                started_at: row.get(5)?,
                                ended_at: row.get(6)?,
                                spent_tokens: row.get(7)?,
                                spent_turns: row.get(8)?,
                            })
                        },
                    )
                    .optional()?)
            })
            .await
    }

    /// 给运行累加用量。
    pub async fn add_run_usage(&self, run_id: &str, tokens: i64, turns: i64) -> Result<()> {
        let run_id = run_id.to_string();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "UPDATE runs SET spent_tokens = spent_tokens + ?2, spent_turns = spent_turns + ?3
                     WHERE id = ?1",
                    params![run_id, tokens, turns],
                )?;
                Ok(())
            })
            .await
    }

    // ---------- 消息 ----------

    /// 追加一条消息（占一个会话级 `seq`）。
    #[allow(clippy::too_many_arguments)]
    pub async fn append_message(
        &self,
        session_id: &str,
        run_id: Option<&str>,
        role: &str,
        content_json: &str,
        provider: Option<&str>,
        model: Option<&str>,
        agent_role: Option<&str>,
    ) -> Result<MessageRow> {
        let session_id = session_id.to_string();
        let run_id = run_id.map(str::to_string);
        let role = role.to_string();
        let content_json = content_json.to_string();
        let provider = provider.map(str::to_string);
        let model = model.map(str::to_string);
        let agent_role = agent_role.map(str::to_string);
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                let seq: i64 = transaction
                    .query_row(
                        "UPDATE sessions SET next_seq = next_seq + 1 WHERE id = ?1 RETURNING next_seq",
                        params![session_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| StoreError::SessionNotFound(session_id.clone()))?;
                transaction.execute(
                    "INSERT INTO messages(session_id, run_id, channel_seq, role, content_json,
                                          provider, model, agent_role, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        session_id,
                        run_id,
                        seq,
                        role,
                        content_json,
                        provider,
                        model,
                        agent_role,
                        now
                    ],
                )?;
                let id = transaction.last_insert_rowid();
                transaction.commit()?;
                Ok(MessageRow {
                    id,
                    session_id,
                    run_id,
                    channel_seq: seq,
                    role,
                    content_json,
                    provider,
                    model,
                    agent_role,
                    created_at: now,
                })
            })
            .await
    }

    /// 会话历史（按 `channel_seq` 升序，取最近 `limit` 条）。
    pub async fn history(&self, session_id: &str, limit: usize) -> Result<Vec<MessageRow>> {
        let session_id = session_id.to_string();
        let limit = limit.clamp(1, 5_000) as i64;
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT id, session_id, run_id, channel_seq, role, content_json, provider, model,
                            agent_role, created_at
                     FROM messages WHERE session_id = ?1 ORDER BY channel_seq DESC LIMIT ?2",
                )?;
                let rows = statement.query_map(params![session_id, limit], |row| {
                    Ok(MessageRow {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        run_id: row.get(2)?,
                        channel_seq: row.get(3)?,
                        role: row.get(4)?,
                        content_json: row.get(5)?,
                        provider: row.get(6)?,
                        model: row.get(7)?,
                        agent_role: row.get(8)?,
                        created_at: row.get(9)?,
                    })
                })?;
                let mut messages = Vec::new();
                for row in rows {
                    messages.push(row?);
                }
                messages.reverse();
                Ok(messages)
            })
            .await
    }

    // ---------- 工具调用 ----------

    /// 记一条工具调用（调用前后各写一次：结束时更新 status / duration）。
    #[allow(clippy::too_many_arguments)]
    pub async fn record_tool_call(
        &self,
        id: &str,
        session_id: &str,
        run_id: Option<&str>,
        tool_name: &str,
        args_json: &str,
        risk: &str,
        status: &str,
        duration_ms: Option<i64>,
    ) -> Result<()> {
        let id = id.to_string();
        let session_id = session_id.to_string();
        let run_id = run_id.map(str::to_string);
        let tool_name = tool_name.to_string();
        let args_json = args_json.to_string();
        let risk = risk.to_string();
        let status = status.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO tool_calls(id, session_id, run_id, tool_name, args_json, risk, status,
                                            started_at, ended_at, duration_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT(id) DO UPDATE SET
                         status = excluded.status,
                         ended_at = excluded.ended_at,
                         duration_ms = excluded.duration_ms",
                    params![
                        id,
                        session_id,
                        run_id,
                        tool_name,
                        args_json,
                        risk,
                        status,
                        now,
                        if duration_ms.is_some() { Some(now.clone()) } else { None },
                        duration_ms
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// 列出一次运行的工具调用（测试与后续 UI 用）。
    pub async fn tool_calls_for_run(&self, run_id: &str) -> Result<Vec<ToolCallRow>> {
        let run_id = run_id.to_string();
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT id, session_id, run_id, tool_name, args_json, risk, status, duration_ms,
                            started_at, ended_at
                     FROM tool_calls WHERE run_id = ?1 ORDER BY started_at ASC, id ASC",
                )?;
                let rows = statement.query_map(params![run_id], |row| {
                    Ok(ToolCallRow {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        run_id: row.get(2)?,
                        tool_name: row.get(3)?,
                        args_json: row.get(4)?,
                        risk: row.get(5)?,
                        status: row.get(6)?,
                        duration_ms: row.get(7)?,
                        started_at: row.get(8)?,
                        ended_at: row.get(9)?,
                    })
                })?;
                let mut calls = Vec::new();
                for row in rows {
                    calls.push(row?);
                }
                Ok(calls)
            })
            .await
    }

    // ---------- 输入队列（steer / followup） ----------

    /// 把一条用户输入排入队（`kind` = `steer` / `followup`）。
    pub async fn enqueue_input(
        &self,
        session_id: &str,
        run_id: Option<&str>,
        kind: &str,
        content_json: &str,
    ) -> Result<i64> {
        let session_id = session_id.to_string();
        let run_id = run_id.map(str::to_string);
        let kind = kind.to_string();
        let content_json = content_json.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO run_queue(session_id, run_id, kind, content_json, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![session_id, run_id, kind, content_json, now],
                )?;
                Ok(conn.last_insert_rowid())
            })
            .await
    }

    /// 取出并标记消费指定种类的排队输入（按入队顺序）。
    pub async fn take_queued_inputs(
        &self,
        session_id: &str,
        kinds: &[&str],
    ) -> Result<Vec<QueuedInput>> {
        let session_id = session_id.to_string();
        let kinds: Vec<String> = kinds.iter().map(|kind| (*kind).to_string()).collect();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let transaction =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let mut collected = Vec::new();
                for kind in &kinds {
                    let mut statement = transaction.prepare(
                        "SELECT id, kind, content_json FROM run_queue
                         WHERE session_id = ?1 AND kind = ?2 AND consumed_at IS NULL
                         ORDER BY id ASC LIMIT 8",
                    )?;
                    let rows = statement.query_map(params![session_id, kind], |row| {
                        Ok(QueuedInput {
                            id: row.get(0)?,
                            kind: row.get(1)?,
                            content_json: row.get(2)?,
                        })
                    })?;
                    for row in rows {
                        collected.push(row?);
                    }
                }
                for item in &collected {
                    transaction.execute(
                        "UPDATE run_queue SET consumed_at = ?2 WHERE id = ?1",
                        params![item.id, now],
                    )?;
                }
                transaction.commit()?;
                Ok(collected)
            })
            .await
    }

    /// 一行一个会话的「系统提示里用的摘要」：最近一条用户消息（用于列表/搜索，M1 未用）。
    pub async fn latest_user_message(&self, session_id: &str) -> Result<Option<String>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT content_json FROM messages WHERE session_id = ?1 AND role = 'user'
                         ORDER BY channel_seq DESC LIMIT 1",
                        params![session_id],
                        |row| row.get(0),
                    )
                    .optional()?)
            })
            .await
    }
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: row.get(0)?,
        title: row.get(1)?,
        cwd: row.get(2)?,
        status: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
        active_run_id: row.get(6)?,
        cwd_trusted: row.get::<_, i64>(7)? != 0,
        parent_session_id: row.get(8)?,
        kind: row.get(9)?,
        subagent_role: row.get(10)?,
    })
}

fn get_session_sync(conn: &Connection, id: &str) -> Result<Option<SessionRow>> {
    Ok(conn
        .query_row(
            "SELECT id, title, cwd, status, created_at, updated_at, active_run_id, cwd_trusted, parent_session_id, kind, subagent_role
             FROM sessions WHERE id = ?1",
            params![id],
            row_to_session,
        )
        .optional()?)
}

/// 给会话追加一条系统通道消息（仓储层小工具，供服务层发 notice 用）。
pub fn notice(session_id: &str, code: &str, text: &str, level: &str) -> NewChannelMessage {
    NewChannelMessage::new(
        session_id,
        Channel::System,
        "notice",
        "run_manager",
        serde_json::json!({ "code": code, "text": text, "level": level }),
    )
}

impl SqliteStore {
    // ---------- 会话级角色覆盖（§4.8，M7 补齐） ----------

    /// 设置/清除会话级角色覆盖（`profile = None` → 删除该覆盖，回退到全局绑定）。
    pub async fn set_session_role(
        &self,
        session_id: &str,
        role: &str,
        profile: Option<&str>,
    ) -> Result<()> {
        let session_id = session_id.to_string();
        let role = role.to_string();
        let profile = profile.map(str::to_string);
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                match profile {
                    Some(profile) => {
                        conn.execute(
                            "INSERT INTO session_role_bindings(session_id, role, profile, updated_at)
                             VALUES (?1, ?2, ?3, ?4)
                             ON CONFLICT(session_id, role) DO UPDATE SET
                                profile = excluded.profile,
                                updated_at = excluded.updated_at",
                            params![session_id, role, profile, now],
                        )?;
                    }
                    None => {
                        conn.execute(
                            "DELETE FROM session_role_bindings WHERE session_id = ?1 AND role = ?2",
                            params![session_id, role],
                        )?;
                    }
                }
                Ok(())
            })
            .await
    }

    /// 列出会话级角色覆盖：`(role, profile_name)`。
    pub async fn list_session_roles(&self, session_id: &str) -> Result<Vec<(String, String)>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT role, profile FROM session_role_bindings WHERE session_id = ?1 ORDER BY role",
                )?;
                let rows = statement.query_map(params![session_id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                let mut list = Vec::new();
                for row in rows {
                    list.push(row?);
                }
                Ok(list)
            })
            .await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::migrations;
    use wc_channel::ChannelStore;

    fn store() -> SqliteStore {
        let db = Db::open_in_memory().unwrap();
        db.run_sync(|conn| {
            migrations::apply(conn)?;
            Ok(())
        })
        .unwrap();
        SqliteStore::new(db)
    }

    #[tokio::test]
    async fn session_crud_and_listing() {
        let store = store();
        store
            .create_session("s_1", Some("first"), Some("/tmp"))
            .await
            .unwrap();
        store.create_session("s_2", None, None).await.unwrap();

        let sessions = store.list_sessions(10).await.unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.iter().all(|s| s.active_run_id.is_none()));

        assert!(store.rename_session("s_2", "second").await.unwrap());
        let renamed = store.get_session("s_2").await.unwrap().unwrap();
        assert_eq!(renamed.title.as_deref(), Some("second"));
        assert!(!store.rename_session("s_missing", "x").await.unwrap());

        assert!(store.delete_session("s_1").await.unwrap());
        assert!(store.get_session("s_1").await.unwrap().is_none());
        assert!(!store.delete_session("s_1").await.unwrap());
    }

    #[tokio::test]
    async fn create_run_is_exclusive_per_session_and_releases_on_terminal() {
        let store = store();
        store.create_session("s_1", None, None).await.unwrap();

        let run = store
            .create_run("s_1", "do the thing")
            .await
            .unwrap()
            .expect("首个运行应创建成功");
        assert_eq!(run.status, "running");
        let session = store.get_session("s_1").await.unwrap().unwrap();
        assert_eq!(session.active_run_id.as_deref(), Some(run.id.as_str()));

        // 已有活动运行 → 第二个 create_run 返回 None（会话互斥）
        assert!(store.create_run("s_1", "again").await.unwrap().is_none());

        store
            .set_run_status(&run.id, "completed", None)
            .await
            .unwrap();
        let session = store.get_session("s_1").await.unwrap().unwrap();
        assert!(session.active_run_id.is_none(), "终态应释放 active_run_id");
        let stored = store.get_run(&run.id).await.unwrap().unwrap();
        assert_eq!(stored.status, "completed");
        assert!(stored.ended_at.is_some());

        // 释放后可以再开一个运行
        assert!(store.create_run("s_1", "next").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn create_run_on_missing_session_is_an_error() {
        let store = store();
        let error = store.create_run("s_missing", "x").await.unwrap_err();
        assert!(matches!(error, StoreError::SessionNotFound(_)), "{error}");
    }

    #[tokio::test]
    async fn messages_share_the_session_sequence_and_replay_in_order() {
        let store = store();
        store.create_session("s_1", None, None).await.unwrap();

        let first = store
            .append_message("s_1", None, "user", r#"{"text":"hi"}"#, None, None, None)
            .await
            .unwrap();
        let second = store
            .append_message(
                "s_1",
                None,
                "assistant",
                r#"{"text":"yo"}"#,
                Some("p"),
                Some("m"),
                Some("executor"),
            )
            .await
            .unwrap();
        assert_eq!(first.channel_seq, 1);
        assert_eq!(second.channel_seq, 2);

        let history = store.history("s_1", 10).await.unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].role, "user");
        assert_eq!(history[1].role, "assistant");

        // 通道消息与消息共用同一个 next_seq
        let saved = store
            .append_batch(vec![notice("s_1", "test", "ceiling", "info")])
            .await
            .unwrap();
        assert_eq!(saved[0].seq, 3, "通道应接着消息占用的序号继续");

        let history = store.history("s_1", 1).await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].role, "assistant");
    }

    #[tokio::test]
    async fn queued_inputs_are_consumed_once() {
        let store = store();
        store.create_session("s_1", None, None).await.unwrap();
        store
            .enqueue_input("s_1", None, "steer", r#"{"text":"hurry"}"#)
            .await
            .unwrap();
        store
            .enqueue_input("s_1", None, "followup", r#"{"text":"then do x"}"#)
            .await
            .unwrap();

        let steers = store.take_queued_inputs("s_1", &["steer"]).await.unwrap();
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].kind, "steer");

        let steers_again = store.take_queued_inputs("s_1", &["steer"]).await.unwrap();
        assert!(steers_again.is_empty(), "已消费的输入不能再取到");

        let followups = store
            .take_queued_inputs("s_1", &["followup"])
            .await
            .unwrap();
        assert_eq!(followups.len(), 1);
    }

    #[tokio::test]
    async fn tool_calls_are_upserted_by_id() {
        let store = store();
        store.create_session("s_1", None, None).await.unwrap();
        store
            .record_tool_call(
                "call_1",
                "s_1",
                Some("r_1"),
                "ls",
                "{}",
                "low",
                "running",
                None,
            )
            .await
            .unwrap();
        store
            .record_tool_call(
                "call_1",
                "s_1",
                Some("r_1"),
                "ls",
                "{}",
                "low",
                "ok",
                Some(12),
            )
            .await
            .unwrap();
        let calls = store.tool_calls_for_run("r_1").await.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].status, "ok");
        assert_eq!(calls[0].duration_ms, Some(12));
    }

    #[tokio::test]
    async fn delete_session_removes_dependent_rows() {
        let store = store();
        store.create_session("s_1", None, None).await.unwrap();
        store
            .append_message("s_1", None, "user", r#"{"text":"hi"}"#, None, None, None)
            .await
            .unwrap();
        store
            .append_batch(vec![notice("s_1", "x", "y", "info")])
            .await
            .unwrap();
        store.create_run("s_1", "g").await.unwrap();

        assert!(store.delete_session("s_1").await.unwrap());
        let remaining: i64 = store
            .db()
            .run(|conn| {
                let mut total = 0i64;
                for table in ["messages", "channel_messages", "runs"] {
                    let count: i64 = conn.query_row(
                        &format!("SELECT COUNT(*) FROM {table} WHERE session_id = 's_1'"),
                        [],
                        |row| row.get(0),
                    )?;
                    total += count;
                }
                let sessions: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM sessions WHERE id = 's_1'",
                    [],
                    |row| row.get(0),
                )?;
                total += sessions;
                Ok(total)
            })
            .await
            .unwrap();
        assert_eq!(remaining, 0);
    }
}
