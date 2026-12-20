//! 子代理编排（agent 侧接口）：runner 通过 [`SubagentHandler`] 派生 / 等待 / 控制 / 检索子代理，
//! 具体实现由服务层（wc-server）提供（子会话 + 运行调度 + 任务白板落库）。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// 派生一个子代理的请求。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubagentSpawnRequest {
    /// 计划节点键（自动派发 plan work 节点时使用；服务层据此关联白板任务）。
    #[serde(default)]
    pub node_key: Option<String>,
    /// 指定已有白板任务 id（可选）。
    #[serde(default)]
    pub task_id: Option<String>,
    pub title: String,
    pub instruction: String,
    #[serde(default)]
    pub acceptance: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub max_turns: Option<u32>,
}

/// 子代理运行结果摘要。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubagentResult {
    pub id: String,
    /// `queued` / `running` / `done` / `failed` / `cancelled`
    pub status: String,
    #[serde(default)]
    pub result_summary: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
}

/// 服务层注入的子代理编排回调。
#[async_trait]
pub trait SubagentHandler: Send + Sync {
    /// 派生子代理（立即返回 queued/running）。
    async fn spawn(&self, request: SubagentSpawnRequest) -> Result<SubagentResult, String>;
    /// 等待子代理到终态（done/failed/cancelled），返回结果摘要。
    async fn wait(&self, subagent_id: &str) -> Result<SubagentResult, String>;
    /// 执行一个子代理编排工具（spawn_subagent/list_subagents/...），返回给模型的文本。
    async fn call(&self, tool: &str, args_json: &str) -> Result<String, String>;
}

/// 子代理编排工具名。
pub const SPAWN_SUBAGENT_TOOL: &str = "spawn_subagent";
pub const LIST_SUBAGENTS_TOOL: &str = "list_subagents";
pub const GET_SUBAGENT_RESULT_TOOL: &str = "get_subagent_result";
pub const STEER_SUBAGENT_TOOL: &str = "steer_subagent";
pub const CANCEL_SUBAGENT_TOOL: &str = "cancel_subagent";
pub const SEARCH_SUBAGENT_TRACES_TOOL: &str = "search_subagent_traces";
pub const GET_SUBAGENT_TRACE_TOOL: &str = "get_subagent_trace";

/// 全部子代理工具名。
pub const SUBAGENT_TOOLS: &[&str] = &[
    SPAWN_SUBAGENT_TOOL,
    LIST_SUBAGENTS_TOOL,
    GET_SUBAGENT_RESULT_TOOL,
    STEER_SUBAGENT_TOOL,
    CANCEL_SUBAGENT_TOOL,
    SEARCH_SUBAGENT_TRACES_TOOL,
    GET_SUBAGENT_TRACE_TOOL,
];
