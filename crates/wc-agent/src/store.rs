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

/// 工具调用开始：落 `running` 行并返回内部审计记录 id。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallStart {
    /// 模型给出的 tool_call id（普通列，可重复）。
    pub call_id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub tool_name: String,
    pub args_json: String,
    pub risk: String,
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
    pub cache_creation_tokens: i64,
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
    pub nodes: Vec<SavePlanNode>,
}

/// 计划节点（落库形态）。
#[derive(Debug, Clone, PartialEq)]
pub struct SavePlanNode {
    pub node_key: String,
    pub title: String,
    pub status: String,
    pub depends_on: Vec<String>,
    pub tool_hint: Option<String>,
    /// 攻击意图（JSON：`AttackIntent`）；通用工程节点为 `None`。
    pub intent_json: Option<String>,
    /// 锚定资产 id 列表。
    pub asset_ids: Vec<String>,
    pub attempts: i64,
    pub position: i64,
}

/// 已落库的计划 + 节点当前状态（恢复时读回）。
#[derive(Debug, Clone, PartialEq)]
pub struct SavedPlan {
    pub id: String,
    pub session_id: String,
    pub objective: String,
    pub revision: i64,
    pub status: String,
    pub analysis: Option<String>,
    pub nodes: Vec<SavedPlanNode>,
}

/// 已落库节点。
#[derive(Debug, Clone, PartialEq)]
pub struct SavedPlanNode {
    pub node_key: String,
    pub title: String,
    pub status: String,
    pub depends_on: Vec<String>,
    pub tool_hint: Option<String>,
    pub intent_json: Option<String>,
    pub asset_ids: Vec<String>,
    pub attempts: i64,
    pub position: i64,
}

/// 待落盘的证据。
#[derive(Debug, Clone, PartialEq)]
pub struct SaveEvidence {
    pub session_id: String,
    pub run_id: Option<String>,
    pub tool_call_id: Option<String>,
    pub node_key: Option<String>,
    /// `tool_output` / `artifact` / `test` / `file`。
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
    /// 模型审批/核验的结构化输出（JSON 字符串）。
    pub details: Option<String>,
}

/// Agent 需要的持久化能力（全部方法必须显式实现，不提供静默默认空实现）。
#[async_trait]
pub trait AgentStore: Send + Sync + 'static {
    /// 记录一条审批决定（落 `approval_decisions` 审计表）。
    async fn record_approval_decision(
        &self,
        record: ApprovalDecisionRecord,
    ) -> Result<(), AgentError>;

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

    /// 单事务追加一条排队补充消息并标记队列已消费（失败整体回滚，消息不丢）。
    async fn append_queued_message(
        &self,
        session_id: &str,
        run_id: Option<&str>,
        role: &str,
        content_json: &str,
        queued_ids: &[i64],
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

    /// 工具调用开始：插入 `running` 审计行并返回内部记录 id。
    async fn begin_tool_call(&self, start: ToolCallStart) -> Result<String, AgentError>;

    /// 工具调用结束：按内部记录 id 更新终态、耗时与可选回填字段。
    async fn finish_tool_call(
        &self,
        record_id: &str,
        status: &str,
        duration_ms: Option<i64>,
        approval_id: Option<&str>,
        evidence_id: Option<&str>,
    ) -> Result<(), AgentError>;

    /// 取出并消费排队输入。
    async fn take_queued_inputs(
        &self,
        session_id: &str,
        kinds: &[&str],
    ) -> Result<Vec<QueuedInputRecord>, AgentError>;

    /// 用量入账（`usage_ledger`）。
    async fn record_usage(&self, entry: UsageEntry) -> Result<(), AgentError>;

    // ---------- 计划 / 证据 / 压缩 / 检查点 ----------

    /// 保存一份计划及其节点（同 id 增量 upsert，保留未变节点时间戳）。
    async fn save_plan(&self, plan: SavePlan) -> Result<(), AgentError>;

    /// 更新计划状态/修订号。
    async fn set_plan_status(
        &self,
        plan_id: &str,
        status: &str,
        revision: i64,
    ) -> Result<(), AgentError>;

    /// 更新节点状态（可选写 attempts）。
    async fn set_node_status(
        &self,
        plan_id: &str,
        node_key: &str,
        status: &str,
        attempts: Option<i64>,
    ) -> Result<(), AgentError>;

    /// 读回计划与节点当前状态（恢复用）。
    async fn load_plan(&self, plan_id: &str) -> Result<Option<SavedPlan>, AgentError>;

    /// 判断会话是否属于给定根会话树（恢复计划归属校验）。
    async fn session_in_tree(
        &self,
        root_session_id: &str,
        candidate_session_id: &str,
    ) -> Result<bool, AgentError>;

    /// 写入证据（内容寻址去重主表 + 每次产出追加关联行）。
    async fn save_evidence(&self, input: SaveEvidence) -> Result<EvidenceRef, AgentError>;

    /// 把证据 id 回填到工具调用审计记录（按内部记录 id）。
    async fn attach_tool_evidence(
        &self,
        record_id: &str,
        evidence_id: &str,
    ) -> Result<(), AgentError>;

    /// 记一条上下文压缩记录。
    async fn record_compaction(&self, input: SaveCompaction) -> Result<(), AgentError>;

    /// 写入运行检查点（`runs.checkpoint_json`）。
    async fn save_checkpoint(&self, run_id: &str, checkpoint_json: &str) -> Result<(), AgentError>;

    /// 读最近一次检查点（会话级，恢复用）。
    async fn latest_checkpoint(&self, session_id: &str) -> Result<Option<String>, AgentError>;

    /// 读本运行关联的证据 id（经 `evidence_links` 精确关联）。
    async fn evidence_for_run(&self, run_id: &str) -> Result<Vec<String>, AgentError>;

    /// 本会话已消耗的 token 总量（重启/恢复后算剩余预算用）。
    async fn session_spent_tokens(&self, session_id: &str) -> Result<i64, AgentError>;

    /// 读一条证据的正文。
    async fn evidence_content(&self, evidence_id: &str) -> Result<Option<String>, AgentError>;

    // ---------------- 任务白板 ----------------

    async fn board_list_tasks(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::board::BoardTask>, AgentError>;

    async fn board_create_task(
        &self,
        task: crate::board::NewBoardTask,
    ) -> Result<Option<crate::board::BoardTask>, AgentError>;

    async fn board_update_task(
        &self,
        id: &str,
        patch: crate::board::BoardTaskPatch,
    ) -> Result<Option<crate::board::BoardTask>, AgentError>;

    async fn board_list_findings(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::board::BoardFinding>, AgentError>;

    /// 会话内的探索事实（`exploration_facts`；供 `task_board_list` 共享给执行器）。
    async fn board_list_facts(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::board::ExplorationFact>, AgentError>;

    async fn board_add_finding(
        &self,
        finding: crate::board::NewBoardFinding,
    ) -> Result<Option<crate::board::BoardFinding>, AgentError>;

    /// 按计划节点同步任务（新建或更新，含状态）。
    #[allow(clippy::too_many_arguments)]
    async fn board_sync_plan_task(
        &self,
        session_id: &str,
        run_id: Option<&str>,
        node_key: &str,
        title: &str,
        description: Option<&str>,
        status: &str,
        owner: Option<&str>,
        position: i64,
    ) -> Result<Option<crate::board::BoardTask>, AgentError>;

    /// 按计划节点更新任务状态 / 概要 / 备注。
    async fn board_set_task_status_by_node(
        &self,
        session_id: &str,
        node_key: &str,
        status: &str,
        result_summary: Option<&str>,
        review_note: Option<&str>,
    ) -> Result<(), AgentError>;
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
