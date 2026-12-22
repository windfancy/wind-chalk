//! Agent 侧存储契约：由 `wc-server` 用 `wc-store` 适配实现（架构上 `wc-agent`
//! 不依赖 `wc-store`，存储能力通过 trait 注入）。

use async_trait::async_trait;

use wc_llm::ToolCall;

/// Agent 层错误（存储/编排）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentError {
    #[error("存储失败: {0}")]
    Store(String),
    #[error("配置错误: {0}")]
    Config(String),
    #[error("会话不存在: {0}")]
    SessionNotFound(String),
}

impl AgentError {
    /// 对外稳定错误码。
    pub fn code(&self) -> wc_core::ErrorCode {
        match self {
            Self::Store(_) => wc_core::ErrorCode::Internal,
            Self::Config(_) => wc_core::ErrorCode::Validation,
            Self::SessionNotFound(_) => wc_core::ErrorCode::NotFound,
        }
    }
}

/// 会话历史里的一行消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageRecord {
    pub id: i64,
    pub channel_seq: i64,
    pub role: String,
    pub content_json: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub agent_role: Option<String>,
}

/// 一次工具调用的记录（写入 `tool_calls`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallRecord {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub tool_name: String,
    pub args_json: String,
    pub risk: String,
    pub status: String,
    pub duration_ms: Option<i64>,
}

/// 排队中的用户输入（steer / followup）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedInputRecord {
    pub id: i64,
    pub kind: String,
    pub content_json: String,
}

/// 一条待入账的用量（由服务层写入 `usage_ledger`）。
#[derive(Debug, Clone, PartialEq)]
pub struct UsageEntry {
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub role: String,
    pub model: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cost_usd: Option<f64>,
    pub price_version: Option<String>,
    /// `ok` / `fallback` / `error`。
    pub status: String,
    pub is_local: bool,
}

/// 待落库的计划（`plans` + `plan_nodes`）。
#[derive(Debug, Clone, PartialEq)]
pub struct SavePlan {
    pub id: String,
    pub session_id: String,
    pub run_id: String,
    pub objective: String,
    pub revision: i64,
    pub status: String,
    pub analysis: Option<String>,
    /// 规划时冻结的授权范围快照（JSON：`{entries, mode}`）。
    pub scope_snapshot_json: Option<String>,
    /// goal 级状态：`pending` / `met` / `unmet`。
    pub goal_status: Option<String>,
    /// 已执行的增量重规划轮数。
    pub loop_count: i64,
    /// goal 级验收判据快照（JSON 字符串数组）。
    pub goal_criteria_json: Option<String>,
    pub nodes: Vec<SavePlanNode>,
}

/// 计划节点（落库形态）。
#[derive(Debug, Clone, PartialEq)]
pub struct SavePlanNode {
    pub node_key: String,
    pub title: String,
    pub kind: String,
    pub status: String,
    pub depends_on: Vec<String>,
    pub tool_hint: Option<String>,
    pub acceptance_json: Option<String>,
    /// 攻击意图（JSON：`AttackIntent`）；通用工程节点为 `None`。
    pub intent_json: Option<String>,
    /// 锚定资产 id 列表。
    pub asset_ids: Vec<String>,
    /// 节点验收判定（JSON：`Verdict`）。
    pub verdict_json: Option<String>,
    pub attempts: i64,
    pub position: i64,
}

/// 已落库的计划 + 节点当前状态（恢复时读回）。
#[derive(Debug, Clone, PartialEq)]
pub struct SavedPlan {
    pub id: String,
    pub objective: String,
    pub revision: i64,
    pub status: String,
    pub analysis: Option<String>,
    pub scope_snapshot_json: Option<String>,
    pub goal_status: Option<String>,
    pub loop_count: i64,
    pub goal_criteria_json: Option<String>,
    pub nodes: Vec<SavedPlanNode>,
}

/// 已落库节点。
#[derive(Debug, Clone, PartialEq)]
pub struct SavedPlanNode {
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

/// 待落库的计划修订记录（`plan_revisions`）。
#[derive(Debug, Clone, PartialEq)]
pub struct SavePlanRevision {
    pub plan_id: String,
    pub revision: i64,
    pub loop_count: i64,
    pub reason: String,
    pub gaps: Vec<String>,
    pub changes_json: Option<String>,
}

/// 待落盘的证据。
#[derive(Debug, Clone, PartialEq)]
pub struct SaveEvidence {
    pub session_id: String,
    pub run_id: Option<String>,
    pub tool_call_id: Option<String>,
    /// `tool_output` / `artifact` / `test`。
    pub kind: String,
    pub bytes: Vec<u8>,
    pub mime: Option<String>,
    pub meta_json: Option<String>,
}

/// 证据写入结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceRef {
    pub id: String,
    pub sha256: String,
    pub bytes: i64,
}

/// 待落库的评估记录。
#[derive(Debug, Clone, PartialEq)]
pub struct SaveEvaluation {
    pub session_id: String,
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    pub criterion_id: Option<String>,
    pub passed: bool,
    pub evidence_refs: Vec<String>,
    pub reason: String,
    /// `deterministic` / `judge`。
    pub source: String,
}

/// 待落库的压缩记录。
#[derive(Debug, Clone, PartialEq)]
pub struct SaveCompaction {
    pub session_id: String,
    pub run_id: Option<String>,
    /// `plan` / `execution` / `eval`。
    pub manager: String,
    pub threshold: i64,
    pub tokens_before: Option<i64>,
    pub tokens_after: Option<i64>,
    pub messages_before: Option<i64>,
    pub messages_after: Option<i64>,
    pub status: String,
    pub reason: Option<String>,
}

/// 一条审批决定记录（落库审计用；`decided_by` = human / turbo / rule / system / timeout）。
#[derive(Debug, Clone)]
pub struct ApprovalDecisionRecord {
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
}

/// Agent 需要的持久化能力。
#[async_trait]
pub trait AgentStore: Send + Sync + 'static {
    /// 记录一条审批决定（默认 no-op；SQLite 实现落 `approval_decisions` 审计表）。
    async fn record_approval_decision(
        &self,
        _record: ApprovalDecisionRecord,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    /// 会话历史（按 `channel_seq` 升序，最近 `limit` 条）。
    async fn history(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<MessageRecord>, AgentError>;

    /// 追加一条消息（占一个会话级 seq）。
    #[allow(clippy::too_many_arguments)]
    async fn append_message(
        &self,
        session_id: &str,
        run_id: Option<&str>,
        role: &str,
        content_json: &str,
        provider: Option<&str>,
        model: Option<&str>,
        agent_role: Option<&str>,
    ) -> Result<MessageRecord, AgentError>;

    /// 更新运行状态（终态会释放会话的 `active_run_id`）。
    async fn set_run_status(
        &self,
        run_id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), AgentError>;

    /// 累加运行用量。
    async fn add_run_usage(&self, run_id: &str, tokens: i64, turns: i64) -> Result<(), AgentError>;

    /// 记录（或更新）一次工具调用。
    async fn record_tool_call(&self, record: ToolCallRecord) -> Result<(), AgentError>;

    /// 取出并消费排队输入。
    async fn take_queued_inputs(
        &self,
        session_id: &str,
        kinds: &[&str],
    ) -> Result<Vec<QueuedInputRecord>, AgentError>;

    /// 用量入账（`usage_ledger`）。
    async fn record_usage(&self, entry: UsageEntry) -> Result<(), AgentError>;

    // ---------- M3：计划 / 证据 / 评估 / 压缩 / 检查点 ----------

    /// 保存一份计划及其节点（覆盖同 id）。
    async fn save_plan(&self, plan: SavePlan) -> Result<(), AgentError>;

    /// 更新计划状态/修订号。
    async fn set_plan_status(
        &self,
        plan_id: &str,
        status: &str,
        revision: i64,
    ) -> Result<(), AgentError>;

    /// 更新 goal 级状态与重规划轮数（默认 no-op；SQLite 实现落 `plans.goal_status/loop_count`）。
    async fn set_plan_goal(
        &self,
        _plan_id: &str,
        _goal_status: &str,
        _loop_count: i64,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    /// 追加一条计划修订记录（默认 no-op；SQLite 实现落 `plan_revisions`）。
    async fn add_plan_revision(&self, _revision: SavePlanRevision) -> Result<(), AgentError> {
        Ok(())
    }

    /// 更新节点状态（可选写 verdict 与 attempts）。
    async fn set_node_status(
        &self,
        plan_id: &str,
        node_key: &str,
        status: &str,
        verdict_json: Option<&str>,
        attempts: Option<i64>,
    ) -> Result<(), AgentError>;

    /// 读回计划与节点当前状态（恢复用）。
    async fn load_plan(&self, plan_id: &str) -> Result<Option<SavedPlan>, AgentError>;

    /// 写入证据（内容寻址 + 去重）。
    async fn save_evidence(&self, input: SaveEvidence) -> Result<EvidenceRef, AgentError>;

    /// 把证据 id 回填到工具调用记录。
    async fn attach_tool_evidence(
        &self,
        tool_call_id: &str,
        evidence_id: &str,
    ) -> Result<(), AgentError>;

    /// 记一条评估结果。
    async fn record_evaluation(&self, input: SaveEvaluation) -> Result<(), AgentError>;

    /// 记一条上下文压缩记录。
    async fn record_compaction(&self, input: SaveCompaction) -> Result<(), AgentError>;

    /// 写入运行检查点（`runs.checkpoint_json`）。
    async fn save_checkpoint(&self, run_id: &str, checkpoint_json: &str) -> Result<(), AgentError>;

    /// 读最近一次检查点（会话级，恢复用）。
    async fn latest_checkpoint(&self, session_id: &str) -> Result<Option<String>, AgentError>;

    /// 读本运行已有的证据 id（judge 只能引用这些）。
    async fn evidence_for_run(&self, run_id: &str) -> Result<Vec<String>, AgentError>;

    /// 本会话已消耗的 token 总量（重启/恢复后算剩余预算用）。
    async fn session_spent_tokens(&self, _session_id: &str) -> Result<i64, AgentError> {
        Ok(0)
    }

    /// 读一条证据的正文（judge 附带证据正文用；默认不支持 → `None`）。
    async fn evidence_content(&self, _evidence_id: &str) -> Result<Option<String>, AgentError> {
        Ok(None)
    }

    // ---------------- 任务白板（默认空实现；SqliteAgentStore 覆盖） ----------------

    async fn board_list_tasks(
        &self,
        _session_id: &str,
    ) -> Result<Vec<crate::board::BoardTask>, AgentError> {
        Ok(Vec::new())
    }

    async fn board_create_task(
        &self,
        _task: crate::board::NewBoardTask,
    ) -> Result<Option<crate::board::BoardTask>, AgentError> {
        Ok(None)
    }

    async fn board_update_task(
        &self,
        _id: &str,
        _patch: crate::board::BoardTaskPatch,
    ) -> Result<Option<crate::board::BoardTask>, AgentError> {
        Ok(None)
    }

    async fn board_list_findings(
        &self,
        _session_id: &str,
    ) -> Result<Vec<crate::board::BoardFinding>, AgentError> {
        Ok(Vec::new())
    }

    async fn board_add_finding(
        &self,
        _finding: crate::board::NewBoardFinding,
    ) -> Result<Option<crate::board::BoardFinding>, AgentError> {
        Ok(None)
    }

    /// 按计划节点同步任务（新建或更新；返回同步后的任务）。
    #[allow(clippy::too_many_arguments)]
    async fn board_sync_plan_task(
        &self,
        _session_id: &str,
        _run_id: Option<&str>,
        _node_key: &str,
        _title: &str,
        _description: Option<&str>,
        _acceptance: Option<&str>,
        _owner: Option<&str>,
        _position: i64,
    ) -> Result<Option<crate::board::BoardTask>, AgentError> {
        Ok(None)
    }

    /// 按计划节点更新任务状态 / 概要 / 验收说明。
    #[allow(clippy::too_many_arguments)]
    async fn board_set_task_status_by_node(
        &self,
        _session_id: &str,
        _node_key: &str,
        _status: &str,
        _result_summary: Option<&str>,
        _review_note: Option<&str>,
    ) -> Result<(), AgentError> {
        Ok(())
    }
}

/// 把工具调用列表转成 JSON（写 `tool_calls` / 消息用）。
pub fn tool_calls_to_json(tool_calls: &[ToolCall]) -> serde_json::Value {
    serde_json::Value::Array(
        tool_calls
            .iter()
            .map(|call| {
                serde_json::json!({
                    "id": call.id,
                    "name": call.name,
                    "arguments": call.arguments,
                })
            })
            .collect(),
    )
}
