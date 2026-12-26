//! 任务白板（agent 侧类型与工具名）：任务下发 / 状态更新 / 关键情报共享。

use serde::{Deserialize, Serialize};

/// 任务白板工具名（仅当 `RunSpec.board_tools = true` 时注入工具列表）。
pub const BOARD_LIST_TOOL: &str = "task_board_list";
pub const BOARD_CREATE_TOOL: &str = "task_board_create";
pub const BOARD_UPDATE_TOOL: &str = "task_board_update";
pub const BOARD_FINDING_TOOL: &str = "board_finding_add";

/// 任务状态（与 `wc-store::board` 一致）。
pub const TASK_STATUSES: &[&str] = &[
    "pending",
    "dispatched",
    "in_progress",
    "done",
    "failed",
    "skipped",
];

/// 一条白板任务。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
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

/// 新建任务输入（agent 工具 / 计划同步用）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    #[serde(default)]
    pub position: i64,
}

/// 任务更新（`None` = 不改）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BoardFinding {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    pub kind: String,
    pub content: String,
    pub source: Option<String>,
    pub created_at: String,
}

/// 一条探索事实（`exploration_facts`：已确认 / 已否定 / 发现；供跨节点、跨子代理共享）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExplorationFact {
    pub id: String,
    pub node_key: Option<String>,
    /// `fact` 已确认 / `negative` 已否定 / `finding` 发现。
    pub kind: String,
    pub fact_type: String,
    pub content: String,
    pub asset_ids: Vec<String>,
    pub evidence_ids: Vec<String>,
    pub source: String,
    pub created_at: String,
}

/// 新建情报输入。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NewBoardFinding {
    pub session_id: String,
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    pub content: String,
    pub source: Option<String>,
}
