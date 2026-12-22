//! `wc-agent`：执行管理器、上下文压缩与运行调度。
//!
//! M1：`ExecutionManager` 最小版（流式 + 工具循环）、单循环骨架、通道事件、瞬时增量。
//! M2：三个管理器的上下文视图与统一阈值压缩器、`digest` 预消化、`planner` 最小版、
//! 多角色运行时接入与用量入账。
//!
//! 后续里程碑：M5 记忆与打磨。

pub mod board;
pub mod context;
pub mod delta;
pub mod digest;
pub mod evaluate;
pub mod guard;
pub mod memory;
pub mod messages;
pub mod plan;
pub mod planner;
pub mod prompt;
pub mod question;
pub mod runner;
pub mod store;
pub mod subagents;
pub mod usage;

pub use board::{
    BOARD_CREATE_TOOL, BOARD_FINDING_TOOL, BOARD_LIST_TOOL, BOARD_UPDATE_TOOL, TASK_STATUSES,
};
pub use context::{
    CompactionConfig, CompactionOutcome, CompactionStatus, ContextView, ContractSummary,
    ManagerKind, PinnedItems, force_compact,
};
pub use delta::{DEFAULT_DELTA_CAPACITY, DeltaBus, DeltaEvent, DeltaKind};
pub use digest::{DigestConfig, DigestOutcome};
pub use evaluate::{
    EvalContext, EvaluationOutcome, EvidenceDraft, GoalVerdict, Verdict, VerdictSource,
    evaluate_goal,
};
pub use guard::{
    Budget, EscalationConfig, EscalationTarget, LoopAction, LoopDetector, LoopVerdict,
};
pub use memory::{
    LongTermOp, MemoryEntry, MemoryEvaluation, MemoryExtraction, MemoryKind, MemoryScope,
    MemoryStore, MemoryWrite, NoMemory, Relation, SourceRef,
};
pub use messages::MessageContent;
pub use plan::{
    Acceptance, AppliedRevision, AttackIntent, NodeKind, NodeStatus, Plan, PlanAsset, PlanNode,
    PlanRevision, apply_revision, goal_criteria,
};
pub use prompt::PromptResource;
pub use question::{NoQuestions, QuestionHandler, QuestionRequest};
pub use runner::{RunManager, RunOutcome, RunSpec, execute};
pub use store::{
    AgentError, AgentStore, ApprovalDecisionRecord, EvidenceRef, MessageRecord, QueuedInputRecord,
    SaveCompaction, SaveEvaluation, SaveEvidence, SavePlan, SavePlanNode, SavePlanRevision,
    SavedPlan, SavedPlanNode, ToolCallRecord, UsageEntry,
};
pub use subagents::{
    CANCEL_SUBAGENT_TOOL, GET_SUBAGENT_RESULT_TOOL, GET_SUBAGENT_TRACE_TOOL, LIST_SUBAGENTS_TOOL,
    SEARCH_SUBAGENT_TRACES_TOOL, SPAWN_SUBAGENT_TOOL, STEER_SUBAGENT_TOOL, SUBAGENT_TOOLS,
    SubagentHandler, SubagentResult, SubagentSpawnRequest,
};
pub use usage::CallStats;
