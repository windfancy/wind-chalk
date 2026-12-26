//! `wc-store`：存储与本地状态。
//!
//! - [`home`]：`~/.wind-chalk` 目录布局（`WIND_CHALK_HOME` 可整体覆盖）
//! - [`secret`]：`keys/secret.key`（32 字节主密钥，0600）
//! - [`lock`]：单实例锁（第二实例拒绝启动，`E_LOCKED`）
//! - [`db`]：SQLite 连接与阻塞/异步桥接（单写线程 + `spawn_blocking`）
//! - [`migrations`]：编号迁移与版本检查（`E_DB_NEWER`）
//! - [`store_channel`]：`ChannelStore` 的 SQLite 实现（事务内取号 + 游标推进）

pub mod approvals;
pub mod assets;
pub mod attachments;
pub mod auth;
pub mod board;
pub mod chat;
pub mod db;
pub mod evidence;
pub mod exploration;
pub mod home;
pub mod llm_records;
pub mod lock;
pub mod memory;
pub mod migrations;
pub mod notify;
pub mod plans;
pub mod profiles;
pub mod questions;
pub mod resource_states;
pub mod review;
pub mod roles;
pub mod secret;
pub mod secrets;
pub mod store_channel;
pub mod subagents;
pub mod usage;
pub mod workspaces;

pub use approvals::{ApprovalDecisionRow, NewApprovalDecision};
pub use assets::{
    ASSET_KINDS, AssetFactRow, AssetGroupRow, AssetRow, NewAsset, NewAssetFact, NewAssetGroup,
    NewTrafficRecord, TrafficRecordRow,
};
pub use attachments::{AttachmentRow, NewAttachment};
pub use board::{BoardFinding, BoardTask, BoardTaskPatch, NewBoardFinding, NewBoardTask};
pub use chat::{MessageRow, QueuedInput, RunRow, SessionRow, ToolCallRow};
pub use db::Db;
pub use evidence::{EvidenceRow, NewEvidence};
pub use exploration::{
    ANCHOR_NODE_TYPES, EDGE_RELS, ExplorationAnchorRow, ExplorationEdgeRow, ExplorationFactRow,
    FACT_KINDS, NewExplorationAnchor, NewExplorationEdge, NewExplorationFact,
};
pub use home::Paths;
pub use llm_records::{LlmRecordFilter, LlmRecordRow, LlmRecordSummary, NewLlmRecord};
pub use lock::InstanceLock;
pub use memory::{MemoryFilter, MemoryRecallRow, MemoryRow, NewMemory};
pub use notify::{NewNotifyChannel, NotifyChannelPatch, NotifyChannelRow, NotifyDeliveryRow};
pub use plans::{NewCompaction, NewPlan, NewPlanNode, PlanNodeRow, PlanRow};
pub use questions::{NewQuestion, QuestionRow};
pub use review::{
    FINDING_FIX_STATUSES, FINDING_POE_LEVELS, FINDING_VERIFICATION_STATUSES, FindingEvidence,
    FindingReview, FindingVerificationPatch, FindingVerificationRow, NewFindingVerification,
    VerificationActor,
};
pub use resource_states::ResourceState;
pub use secrets::SecretBox;
pub use store_channel::SqliteStore;
pub use subagents::{NewSubagent, SUBAGENT_STATUSES, SubagentPatch, SubagentRow};
pub use usage::{UsageRecord, UsageSummaryRow};
pub use workspaces::{NewWorkspace, WorkspaceRow};

use wc_core::ErrorCode;

/// 存储层错误。`code()` 给出对外稳定错误码。
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("主目录不可写: {0}")]
    HomeNotWritable(String),
    #[error("实例锁被占用: {0}")]
    Locked(String),
    #[error("数据库版本比程序新（库 v{found}，程序支持到 v{supported}）")]
    DbNewer { found: i64, supported: i64 },
    #[error("迁移失败: {0}")]
    Migration(String),
    #[error("密钥文件缺失或已损坏: {0}")]
    KeyMismatch(String),
    #[error("SQLite 错误: {0}")]
    Sqlite(String),
    #[error("IO 错误: {0}")]
    Io(String),
    #[error("参数不合法: {0}")]
    Invalid(String),
    #[error("未找到会话: {0}")]
    SessionNotFound(String),
    #[error("未找到: {0}")]
    NotFound(String),
    #[error("冲突: {0}")]
    Conflict(String),
}

impl StoreError {
    /// 对外稳定错误码。
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::HomeNotWritable(_) => ErrorCode::HomeNotWritable,
            Self::Locked(_) => ErrorCode::Locked,
            Self::DbNewer { .. } => ErrorCode::DbNewer,
            Self::Migration(_) => ErrorCode::MigrationFailed,
            Self::KeyMismatch(_) => ErrorCode::KeyMismatch,
            Self::Sqlite(_) | Self::Io(_) => ErrorCode::Internal,
            Self::Invalid(_) => ErrorCode::Validation,
            Self::SessionNotFound(_) | Self::NotFound(_) => ErrorCode::NotFound,
            Self::Conflict(_) => ErrorCode::Conflict,
        }
    }

    /// 转成对外错误信封（消息过脱敏；SQL/IO/迁移细节只进服务端日志，不外泄）。
    pub fn to_api(&self) -> wc_core::ApiError {
        match self {
            Self::Sqlite(_) | Self::Io(_) | Self::Migration(_) | Self::HomeNotWritable(_) | Self::KeyMismatch(_) => {
                tracing::error!(error = %self, "存储层内部错误");
                let error_id = wc_core::ids::new_id("err");
                wc_core::ApiError::new(self.code(), format!("存储服务内部错误（错误编号 {error_id}），请查看服务端日志"))
                    .with_error_id(error_id)
            }
            _ => wc_core::ApiError::new(self.code(), self.to_string()),
        }
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error.to_string())
    }
}

impl From<std::io::Error> for StoreError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

/// 存储层 `Result`。
pub type Result<T> = std::result::Result<T, StoreError>;
