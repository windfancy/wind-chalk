//! 运行调度器与执行管理器（M1 最小版）。
//!
//! `execute` 是一个「同步顺序推进」的单循环（§3.6）：读历史 → 调 executor → 执行工具 →
//! 再调 executor → …，所有跨模块事实都经通道发布（`execution.*` / `system.*`），
//! 流式增量经 [`DeltaBus`] 广播（不落库）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use wc_channel::{ChannelWriter, NewChannelMessage};
use wc_core::{Channel, ErrorCode};
use wc_llm::{
    AssistantEvent, ChatMessage, ChatRequest, Provider, Role, ToolCallAccumulator, ToolSpec, Usage,
};
use wc_tools::{ASK_QUESTION_TOOL, RiskLevel, ToolContext, ToolOutcome, ToolRegistry, ToolStatus};

use crate::context::{
    CompactionConfig, CompactionOutcome, CompactionStatus, ContextView, ManagerKind, PinnedItems,
};
use crate::delta::{DeltaBus, DeltaEvent, DeltaKind};
use crate::digest::DigestConfig;
use crate::evaluate::{EvalContext, evaluate_acceptance};
use crate::guard::{Budget, EscalationConfig, LoopAction, LoopDetector, LoopVerdict};
use crate::memory;
use crate::messages::MessageContent;
use crate::plan::{Acceptance, NodeKind, NodeStatus, PlanNode};
use crate::prompt;
use crate::question::{QuestionHandler, QuestionRequest, normalize_prompt};
use crate::store::{
    AgentStore, SaveEvaluation, SaveEvidence, SavePlan, SavePlanNode, ToolCallRecord, UsageEntry,
};
use crate::usage::CallStats;
use wc_core::roles::Role as AgentRole;
use wc_tools::{
    ApprovalDecision, ApprovalHandler, ApprovalRequest, Gate, GateOutcome, args_hash, scope_key,
};

/// 读取历史消息的条数上限（M1 未接压缩，先用固定窗口）。
pub const DEFAULT_HISTORY_LIMIT: usize = 60;
/// 单次工具调用的默认超时。
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(120);
/// 工具输出内联进 transcript 的默认字节上限（超出则截断并提示证据 id）。
pub const DEFAULT_INLINE_OUTPUT_BYTES: usize = 51_200;

/// 一次运行所需的全部依赖（由服务层装配）。
pub struct RunSpec {
    pub session_id: String,
    pub run_id: String,
    pub workdir: PathBuf,
    /// 工具执行的工作目录（= workdir；保留字段便于 M3 起区分会话 cwd 与项目根）。
    pub allow_risk: RiskLevel,
    pub tools: Arc<ToolRegistry>,
    pub provider: Arc<dyn Provider>,
    pub store: Arc<dyn AgentStore>,
    pub channel: ChannelWriter,
    pub deltas: DeltaBus,
    pub cancel: CancellationToken,
    pub tool_timeout: Duration,
    pub history_limit: usize,
    /// 多角色运行时（M2）。`None` 时退化为 M1 的单 provider 行为：不压缩、不 digest、不规划。
    pub roles: Option<Arc<wc_llm::ModelRuntime>>,
    /// 统一压缩配置（三个管理器共用，§4.4）。
    pub compaction: CompactionConfig,
    /// digest 配置（默认关）。
    pub digest: DigestConfig,
    /// executor 的有效工作窗口（压缩阈值与估算的分母）。
    pub context_window: usize,
    /// 是否在运行开始让 planner 出计划（默认开启；未显式绑定 planner 时用当前激活模型兜底）。
    pub enable_planning: bool,
    /// 恢复用：已落库的计划 id（跳过已完成节点）。
    pub resume_plan_id: Option<String>,
    /// 计划节点数上限。
    pub max_plan_nodes: usize,
    /// 审批门（规则 + 会话授权）；`None` 时不做审批校验（M1 行为）。
    pub gate: Option<Arc<Gate>>,
    /// 审批处理器（挂起等人工）；`None` → 需要审批的调用直接拒。
    pub approvals: Option<Arc<dyn ApprovalHandler>>,
    /// 工具输出用随机 nonce 包裹（§5.3，默认开）。
    pub boundary_wrap: bool,
    /// 运行级预算（tokens/turns + 收尾区）。
    pub budget: Budget,
    /// 循环检测阈值（同签名同结果连续次数；0 = 关）。
    pub loop_threshold: usize,
    /// 循环命中后的动作。
    pub loop_action: LoopAction,
    /// 工具输出是否写入证据库（并在 tool.result 事件里带 evidence_id）。
    /// 默认 `false`（嵌入方决定）；服务层固定开启。
    pub tool_evidence: bool,
    /// 工具输出内联进 transcript 的字节上限（`tools.inline_output_bytes`；超出则截断并提示证据 id）。
    pub inline_output_bytes: usize,
    /// 运行级墙钟超时（`limits.run_timeout_minutes`；`None` = 不限）。
    pub run_timeout: Option<Duration>,
    /// judge 是否附带证据正文（`judge.send_evidence_body`）。
    pub judge_send_evidence_body: bool,
    /// 循环检测状态（运行时可变）。
    pub loops: std::sync::Mutex<LoopDetector>,
    /// 运行开始前本会话已消耗的 token（重启后算剩余预算用）。
    pub prior_spent_tokens: u64,
    /// 问答处理器（`ask_question` 挂起等人工）；`None` 时直接按「未回答」返回。
    pub questions: Option<Arc<dyn QuestionHandler>>,
    /// `ask_question` 超时（默认 30 分钟，§5.5）。
    pub question_timeout: Duration,
    /// 升级配置（§4.8：工具参数连续解析失败 → pause）。
    pub escalation: EscalationConfig,
    /// 记忆存储（M5）；`None` 时不召回也不抽取。
    pub memory: Option<Arc<dyn crate::memory::MemoryStore>>,
    /// 是否召回注入（`memory.enabled`）。
    pub memory_enabled: bool,
    /// 是否在成功结束后用 memory 角色抽取（`memory.enabled`）。
    pub memory_extract: bool,
    /// 召回注入的 token 预算（`memory.recall_max_tokens`）。
    pub memory_recall_tokens: usize,
    /// skills / prompt-templates 注入 system prompt 的总字符预算（`prompts.recall_max_chars`）。
    pub prompt_recall_max_chars: usize,
    /// 发给模型时保留最近几条工具输出原文（`context.keep_recent_tool_results`）。
    pub keep_recent_tool_results: usize,
    /// 旧工具输出超过多少字符才折叠（`context.fold_tool_result_min_chars`）。
    pub fold_tool_result_min_chars: usize,
    /// 注入 system prompt 的提示资源（skills / prompt-templates，§5.4）。
    pub prompt_resources: Vec<crate::prompt::PromptResource>,
    /// 启动时要发给通道的告警（如项目配置未信任）。
    pub prompt_warnings: Vec<String>,
    /// 是否启用任务白板工具（task_board_* / board_finding_add）；服务层开启，单测默认关。
    pub board_tools: bool,
    /// 额外工具使用说明（CLI-tool 的可执行文件路径 / argv 模板 / 参数 schema；注入执行器与规划器上下文）。
    pub tool_manifest: Vec<crate::prompt::ToolManifestEntry>,
    /// 根会话 id：任务白板 / 关键情报 / 记忆召回 / 子代理列表挂在这里（子代理默认指向父会话）。
    pub root_session_id: String,
    /// 子代理 id（仅子代理运行）。
    pub subagent_id: Option<String>,
    /// 子代理深度（根 = 0）。
    pub subagent_depth: u32,
    /// 子代理编排回调（服务层装配；单测默认 None）。
    pub subagent_handler: Option<Arc<dyn crate::subagents::SubagentHandler>>,
    /// 是否注入子代理编排工具。
    pub subagent_tools: bool,
    /// 是否允许派生下一级子代理。
    pub spawn_subagent_allowed: bool,
    /// 计划 work 节点是否自动并发派发给子代理（subagents.auto）。
    pub auto_subagents: bool,
}

impl RunSpec {
    /// 用默认上限构造（服务层只覆盖必要字段）。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        workdir: PathBuf,
        tools: Arc<ToolRegistry>,
        provider: Arc<dyn Provider>,
        store: Arc<dyn AgentStore>,
        channel: ChannelWriter,
        deltas: DeltaBus,
        cancel: CancellationToken,
    ) -> Self {
        let session_id = session_id.into();
        Self {
            root_session_id: session_id.clone(),
            session_id,
            run_id: run_id.into(),
            workdir,
            allow_risk: tools.ceiling(),
            tools,
            provider,
            store,
            channel,
            deltas,
            cancel,
            tool_timeout: DEFAULT_TOOL_TIMEOUT,
            history_limit: DEFAULT_HISTORY_LIMIT,
            roles: None,
            compaction: CompactionConfig::default(),
            digest: DigestConfig::default(),
            context_window: 32_000,
            enable_planning: false,
            board_tools: false,
            tool_manifest: Vec::new(),
            subagent_id: None,
            subagent_depth: 0,
            subagent_handler: None,
            subagent_tools: false,
            spawn_subagent_allowed: false,
            auto_subagents: false,
            resume_plan_id: None,
            max_plan_nodes: crate::plan::MAX_PLAN_NODES,
            gate: None,
            approvals: None,
            boundary_wrap: true,
            budget: Budget::default(),
            loop_threshold: 3,
            loop_action: LoopAction::Notice,
            tool_evidence: false,
            inline_output_bytes: DEFAULT_INLINE_OUTPUT_BYTES,
            run_timeout: None,
            judge_send_evidence_body: true,
            loops: std::sync::Mutex::new(LoopDetector::new()),
            prior_spent_tokens: 0,
            questions: None,
            question_timeout: Duration::from_secs(
                wc_core::settings::int_or(None, "limits.question_timeout_seconds").max(1) as u64,
            ),
            escalation: EscalationConfig::default(),
            memory: None,
            memory_enabled: true,
            memory_extract: true,
            memory_recall_tokens: 800,
            prompt_recall_max_chars: crate::prompt::PROMPT_RESOURCES_DEFAULT_MAX_CHARS,
            keep_recent_tool_results: 6,
            fold_tool_result_min_chars: 400,
            prompt_resources: Vec::new(),
            prompt_warnings: Vec::new(),
        }
    }
}

/// 运行结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    /// 终态：`completed` / `failed` / `cancelled`。
    pub status: &'static str,
    pub error: Option<String>,
    pub turns: usize,
    pub tokens: u64,
}

/// 会话 → 取消令牌的登记表（同一会话同一时刻只允许一个运行，§3.4 会话互斥）。
#[derive(Clone, Default)]
pub struct RunManager {
    active: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

impl RunManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一个活动运行；返回 `false` 表示该会话已有活动运行。
    pub fn register(&self, session_id: &str, token: CancellationToken) -> bool {
        match self.active.lock() {
            Ok(mut map) => {
                if map.contains_key(session_id) {
                    return false;
                }
                map.insert(session_id.to_string(), token);
                true
            }
            Err(_) => false,
        }
    }

    /// 注销（运行结束时调用）。
    pub fn finish(&self, session_id: &str) {
        if let Ok(mut map) = self.active.lock() {
            map.remove(session_id);
        }
    }

    /// 取消某会话的活动运行；返回是否命中。
    pub fn cancel(&self, session_id: &str) -> bool {
        match self.active.lock() {
            Ok(map) => match map.get(session_id) {
                Some(token) => {
                    token.cancel();
                    true
                }
                None => false,
            },
            Err(_) => false,
        }
    }

    /// 该会话是否有活动运行。
    pub fn is_running(&self, session_id: &str) -> bool {
        self.active
            .lock()
            .map(|map| map.contains_key(session_id))
            .unwrap_or(false)
    }

    /// 当前活动运行数（健康检查/诊断）。
    pub fn active_count(&self) -> usize {
        self.active.lock().map(|map| map.len()).unwrap_or(0)
    }
}

/// 执行一次运行，直到终态。**不会 panic**：任何错误都转成终态与通道事件。
pub async fn execute(spec: RunSpec) -> RunOutcome {
    let started = Instant::now();
    emit_run_state(&spec, None, "running", None);

    let mut tool_specs: Vec<ToolSpec> = spec
        .tools
        .spec_tuples()
        .into_iter()
        .map(|(name, description, parameters)| ToolSpec {
            name,
            description,
            parameters,
        })
        .collect();
    // ask_question 由 agent 拦截，不在 ToolRegistry 里，但必须告知模型它可以用。
    tool_specs.push(ToolSpec {
        name: ASK_QUESTION_TOOL.to_string(),
        description: "向用户提问并等待回答（只在确实缺少关键信息、且无法从工作目录推断时使用）。"
            .to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "question": { "type": "string", "description": "要问用户的问题" },
                "options": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "可选：候选回答，用户可以直接点选"
                }
            },
            "required": ["question"]
        }),
    });
    // 任务白板工具（仅服务层启用）：让 planner/executor 能查看任务、更新状态、提交验收摘要、共享关键情报。
    if spec.board_tools {
        tool_specs.push(ToolSpec {
            name: crate::board::BOARD_LIST_TOOL.to_string(),
            description: "查看任务白板：返回当前会话的任务列表（id/状态/验收定义/结果概要）与最新关键情报。".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "status": { "type": "string", "description": "可选：只返回某状态的任务（pending/dispatched/in_progress/review/done/rejected/failed）" }
                }
            }),
        });
        tool_specs.push(ToolSpec {
            name: crate::board::BOARD_CREATE_TOOL.to_string(),
            description: "在白板上新建一个子任务（拆解出的子任务），带验收标准与负责人。".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "任务标题" },
                    "description": { "type": "string", "description": "任务说明" },
                    "acceptance": { "type": "string", "description": "验收标准（可验证、可判定）" },
                    "owner": { "type": "string", "description": "负责人/执行角色（如 executor / judge）" }
                },
                "required": ["title"]
            }),
        });
        tool_specs.push(ToolSpec {
            name: crate::board::BOARD_UPDATE_TOOL.to_string(),
            description: "更新任务白板上的任务：改状态（in_progress=进行中 / review=提交验收 / failed=失败）、写结果概要或验收说明。验收通过/驳回由人工或验收器完成。".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "任务 id（或计划节点键，如 T1）" },
                    "status": { "type": "string", "description": "in_progress | review | failed" },
                    "result_summary": { "type": "string", "description": "执行结果概要（提交验收时必填）" },
                    "review_note": { "type": "string", "description": "验收/驳回说明" }
                },
                "required": ["task_id"]
            }),
        });
        tool_specs.push(ToolSpec {
            name: crate::board::BOARD_FINDING_TOOL.to_string(),
            description:
                "向任务白板共享一条关键情报（发现/风险/决策/事实），供其他智能体与用户查看。"
                    .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "content": { "type": "string", "description": "情报内容" },
                    "kind": { "type": "string", "description": "insight | risk | decision | fact" },
                    "task_id": { "type": "string", "description": "可选：关联任务 id" }
                },
                "required": ["content"]
            }),
        });
    }
    // 子代理编排工具（服务层开启）：派生 / 查看 / 结果 / 纠偏 / 取消 / 过程检索。
    if spec.subagent_tools {
        if spec.spawn_subagent_allowed {
            tool_specs.push(ToolSpec {
                name: crate::subagents::SPAWN_SUBAGENT_TOOL.to_string(),
                description: "派生子代理（独立子会话并行执行任务，共享任务白板与关键情报）。立即返回 subagent_id；子代理完成后会自动把结果概要/验收信息写回白板。".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "title": { "type": "string", "description": "子代理任务标题" },
                        "instruction": { "type": "string", "description": "给子代理的完整任务指令（目标/边界/完成标准）" },
                        "acceptance": { "type": "string", "description": "可选：验收标准" },
                        "task_id": { "type": "string", "description": "可选：关联已有任务白板任务 id" },
                        "role": { "type": "string", "description": "可选：角色（默认 executor）" },
                        "max_turns": { "type": "integer", "description": "可选：最大轮次" }
                    },
                    "required": ["title", "instruction"]
                }),
            });
        }
        tool_specs.push(ToolSpec {
            name: crate::subagents::LIST_SUBAGENTS_TOOL.to_string(),
            description: "列出当前会话的子代理（状态/任务/结果概要/时间）。".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "status": { "type": "string", "description": "可选：只筛某状态（queued/running/done/failed/cancelled）" }
                }
            }),
        });
        tool_specs.push(ToolSpec {
            name: crate::subagents::GET_SUBAGENT_RESULT_TOOL.to_string(),
            description: "读取某个子代理的结果概要、错误与最近执行过程。".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "subagent_id": { "type": "string", "description": "子代理 id" }
                },
                "required": ["subagent_id"]
            }),
        });
        tool_specs.push(ToolSpec {
            name: crate::subagents::STEER_SUBAGENT_TOOL.to_string(),
            description: "向运行中的子代理发送纠偏/补充信息（不打断当前轮，下一轮生效）。"
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "subagent_id": { "type": "string", "description": "子代理 id" },
                    "message": { "type": "string", "description": "纠偏/补充内容" }
                },
                "required": ["subagent_id", "message"]
            }),
        });
        tool_specs.push(ToolSpec {
            name: crate::subagents::CANCEL_SUBAGENT_TOOL.to_string(),
            description: "取消一个排队中或运行中的子代理。".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "subagent_id": { "type": "string", "description": "子代理 id" }
                },
                "required": ["subagent_id"]
            }),
        });
        tool_specs.push(ToolSpec {
            name: crate::subagents::SEARCH_SUBAGENT_TRACES_TOOL.to_string(),
            description:
                "按关键字检索其他子代理的执行过程（消息/工具调用），用于复用它们的观察与结论。"
                    .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "关键字" },
                    "limit": { "type": "integer", "description": "最多返回条数（默认 10）" }
                },
                "required": ["query"]
            }),
        });
        tool_specs.push(ToolSpec {
            name: crate::subagents::GET_SUBAGENT_TRACE_TOOL.to_string(),
            description: "查看某个子代理的最近执行过程（消息片段）。".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "subagent_id": { "type": "string", "description": "子代理 id" },
                    "limit": { "type": "integer", "description": "最近条数（默认 12）" }
                },
                "required": ["subagent_id"]
            }),
        });
    }
    let tool_pairs: Vec<(String, String)> = tool_specs
        .iter()
        .map(|spec| (spec.name.clone(), spec.description.clone()))
        .collect();

    let mut system_text =
        prompt::system_prompt_with_manifest(&spec.workdir, &tool_pairs, &spec.tool_manifest);
    if let Some(subagent_id) = &spec.subagent_id {
        system_text.push_str(&format!(
            "\n[子代理模式]\n你是子代理（id={subagent_id}，深度 {}）。只完成分配给你的任务；完成后用 task_board_update 把任务状态置为 review 并填写 result_summary（结果概要）。可用 task_board_list 查看白板任务与关键情报；可用 search_subagent_traces / get_subagent_trace 参考其他子代理的过程与结论；重要发现用 board_finding_add 共享；遇到阻塞/关键错误在结果概要中说明。\n",
            spec.subagent_depth
        ));
    }
    let mut messages: Vec<ChatMessage> = vec![ChatMessage::system(system_text)];
    // 先加载会话历史，后面的记忆召回可以按当前请求做相关度排序。
    match spec
        .store
        .history(&spec.session_id, spec.history_limit)
        .await
    {
        Ok(records) => {
            for record in records {
                let role = Role::parse(&record.role).unwrap_or(Role::User);
                let content = MessageContent::from_json(&record.content_json);
                messages.push(content.to_chat_message(role));
            }
        }
        Err(error) => {
            return finalize(
                &spec,
                "failed",
                Some(format!("读取会话历史失败: {error}")),
                0,
                Usage::default(),
                started,
            )
            .await;
        }
    }
    // 记忆召回注入（M5）：只取本会话 L1 + 最近 L2 + 已接受的 L3，按 token 预算截断。
    if spec.memory_enabled
        && let Some(store) = spec.memory.clone()
    {
        let today = wc_core::clock::now_rfc3339();
        let today = today.get(..10).unwrap_or("").to_string();
        let recall_query = messages
            .iter()
            .rev()
            .find(|message| message.role == Role::User)
            .map(|message| message.content.clone())
            .unwrap_or_default();
        match store.recall(&spec.root_session_id, &today).await {
            Ok(entries) if !entries.is_empty() => {
                let ordered = memory::order_for_recall_for_query(entries, &recall_query);
                let (block, used) = memory::recall_block(&ordered, spec.memory_recall_tokens);
                if !block.is_empty()
                    && let Some(system) = messages.first_mut()
                {
                    system.content.push_str("\n\n");
                    system.content.push_str(&block);
                    publish(
                        &spec,
                        Channel::System,
                        "notice",
                        "memory_manager",
                        json!({
                            "code": "memory.recalled",
                            "text": format!("召回记忆 {used} 条"),
                            "level": "info",
                            "entries": used,
                            "tokens": crate::context::estimate_text_tokens(&block),
                        }),
                    );
                }
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "记忆召回失败"),
        }
    }
    if spec.boundary_wrap
        && let Some(system) = messages.first_mut()
    {
        system.content.push_str("\n\n");
        system.content.push_str(wc_tools::BOUNDARY_NOTICE);
    }
    // 提示资源注入（M6，§5.4）：技能带正文（截断），模板只列名字；同时把未信任告警发到通道。
    if !spec.prompt_resources.is_empty() {
        let block = prompt::render_prompt_resources_with_budget(
            &spec.prompt_resources,
            spec.prompt_recall_max_chars,
        );
        if !block.is_empty()
            && let Some(system) = messages.first_mut()
        {
            system.content.push_str("\n\n");
            system.content.push_str(&block);
            let skills = spec
                .prompt_resources
                .iter()
                .filter(|resource| resource.kind == "skill")
                .count();
            let templates = spec
                .prompt_resources
                .iter()
                .filter(|resource| resource.kind == "template")
                .count();
            publish(
                &spec,
                Channel::System,
                "notice",
                "prompt_manager",
                json!({
                    "code": "prompt.resources",
                    "text": format!("注入提示资源：{skills} 个技能、{templates} 个模板"),
                    "level": "info",
                    "skills": skills,
                    "templates": templates,
                }),
            );
        }
    }
    for warning in &spec.prompt_warnings {
        publish(
            &spec,
            Channel::System,
            "notice",
            "prompt_manager",
            json!({
                "code": "project_config_untrusted",
                "text": warning,
                "level": "warn",
            }),
        );
    }

    let mut total_usage = Usage::default();
    let mut turns = 0usize;
    let mut wrap_up_sent = false;
    let mut arg_failures = 0usize;

    // ---- 计划路径（M3）：生成计划或从检查点恢复，按节点推进 ----
    if let Some(state) = setup_plan(&spec, &mut messages).await {
        return execute_plan(spec, messages, tool_specs, state, started).await;
    }

    for turn in 0..spec.budget.max_turns.max(1) {
        if spec.cancel.is_cancelled() {
            return finalize(&spec, "cancelled", None, turns, total_usage, started).await;
        }
        if run_timeout_reached(&spec, started) {
            return finalize_run_timeout(&spec, turns, total_usage, started).await;
        }
        let spent = spec.prior_spent_tokens + total_usage.total();
        if spec.budget.tokens_exhausted(spent) {
            publish(
                &spec,
                Channel::System,
                "notice",
                "run_manager",
                json!({
                    "code": "budget_exhausted",
                    "text": format!("token 预算耗尽（已用 {spent} / 上限 {}）", spec.budget.max_tokens),
                    "level": "warn",
                }),
            );
            return finalize(
                &spec,
                "budget_exhausted",
                Some("预算耗尽".into()),
                turns,
                total_usage,
                started,
            )
            .await;
        }
        if !wrap_up_sent && spec.budget.in_wrap_up(turn) {
            wrap_up_sent = true;
            messages.push(ChatMessage::user(
                "预算即将耗尽：请停止探索，直接给出当前结论与未完成的事项。",
            ));
        }
        inject_queued(&spec, &mut messages, &["steer"]).await;
        turns = turn + 1;

        // ---- 上下文压缩（超阈值才压；阈值来自统一配置，§4.4）----
        if let Some(roles) = spec.roles.clone() {
            let system_text = messages
                .first()
                .map(|message| message.content.clone())
                .unwrap_or_default();
            let config = spec.compaction;
            let tokens_now = crate::context::request_tokens(&system_text, &tool_specs, &messages);
            if crate::context::should_compact(&config, spec.context_window, tokens_now) {
                compact_now(
                    &spec,
                    &roles,
                    &tool_specs,
                    &mut messages,
                    &system_text,
                    false,
                    turn,
                )
                .await;
            }
        }

        let mut overflow_retried = false;
        let mut stream = loop {
            let request = ChatRequest {
                model: String::new(),
                messages: crate::context::fold_old_tool_results(
                    &messages,
                    spec.keep_recent_tool_results,
                    spec.fold_tool_result_min_chars,
                ),
                tools: tool_specs.clone(),
                temperature: None,
                max_output: None,
                thinking: None,
            };
            match spec.provider.stream(request).await {
                Ok(stream) => break stream,
                Err(error) => {
                    // 上下文超限：压一次再试一次（§4.8.1），而不是直接让 run 失败。
                    if error.code() == ErrorCode::ContextOverflow
                        && !overflow_retried
                        && let Some(roles) = spec.roles.clone()
                    {
                        overflow_retried = true;
                        let system_text = messages
                            .first()
                            .map(|message| message.content.clone())
                            .unwrap_or_default();
                        compact_now(
                            &spec,
                            &roles,
                            &tool_specs,
                            &mut messages,
                            &system_text,
                            true,
                            turn,
                        )
                        .await;
                        continue;
                    }
                    publish_error(&spec, &error, "provider");
                    return finalize(
                        &spec,
                        "failed",
                        Some(error.summary()),
                        turns,
                        total_usage,
                        started,
                    )
                    .await;
                }
            }
        };

        let mut text = String::new();
        let mut accumulator = ToolCallAccumulator::new();
        let mut turn_usage = Usage::default();
        let mut stream_error: Option<wc_llm::LlmError> = None;

        loop {
            let next = tokio::select! {
                _ = spec.cancel.cancelled() => {
                    drop(stream);
                    return finalize(&spec, "cancelled", None, turns, total_usage, started).await;
                }
                next = stream.next() => next,
            };
            match next {
                None => break,
                Some(Err(error)) => {
                    stream_error = Some(error);
                    break;
                }
                Some(Ok(event)) => match event {
                    AssistantEvent::TextDelta(delta) => {
                        text.push_str(&delta);
                        spec.deltas.publish(DeltaEvent::new(
                            &spec.session_id,
                            &spec.run_id,
                            turn,
                            DeltaKind::Text,
                            delta,
                        ));
                    }
                    AssistantEvent::ThinkingDelta(delta) => {
                        spec.deltas.publish(DeltaEvent::new(
                            &spec.session_id,
                            &spec.run_id,
                            turn,
                            DeltaKind::Thinking,
                            delta,
                        ));
                    }
                    AssistantEvent::ToolCallDelta {
                        index,
                        id,
                        name,
                        arguments_delta,
                    } => accumulator.apply(index, id.as_deref(), name.as_deref(), &arguments_delta),
                    AssistantEvent::Usage(usage) => turn_usage = usage,
                    AssistantEvent::Finish { .. } => {}
                },
            }
        }

        if let Some(error) = stream_error {
            // 已经吐出的文本仍然落库，便于排查半截回答。
            if !text.is_empty() {
                let content = MessageContent::text(&text);
                let _ = spec
                    .store
                    .append_message(
                        &spec.session_id,
                        Some(&spec.run_id),
                        "assistant",
                        &content.to_json(),
                        Some(spec.provider.model()),
                        Some(spec.provider.model()),
                        Some("executor"),
                    )
                    .await;
            }
            publish_error(&spec, &error, "provider_stream");
            return finalize(
                &spec,
                "failed",
                Some(error.summary()),
                turns,
                total_usage,
                started,
            )
            .await;
        }

        total_usage.input += turn_usage.input;
        total_usage.output += turn_usage.output;
        total_usage.cache_read += turn_usage.cache_read;

        let tool_calls = accumulator.finish();
        let content = MessageContent::with_tools(&text, tool_calls.clone());

        if (!text.is_empty() || !tool_calls.is_empty())
            && let Err(error) = spec
                .store
                .append_message(
                    &spec.session_id,
                    Some(&spec.run_id),
                    "assistant",
                    &content.to_json(),
                    Some(spec.provider.model()),
                    Some(spec.provider.model()),
                    Some("executor"),
                )
                .await
        {
            tracing::warn!(%error, "助手消息落库失败");
        }
        let _ = spec
            .store
            .add_run_usage(&spec.run_id, turn_usage.total() as i64, 1)
            .await;

        let (executor_profile, executor_is_local) = spec
            .roles
            .as_ref()
            .and_then(|roles| roles.executor_profile())
            .map(|profile| (profile.name.clone(), profile.is_local()))
            .unwrap_or_else(|| (spec.provider.model().to_string(), false));
        record_call(
            &spec,
            &CallStats {
                role: AgentRole::Executor,
                profile: executor_profile,
                model: spec.provider.model().to_string(),
                is_local: executor_is_local,
                usage: turn_usage,
                fallbacks: Vec::new(),
            },
            Some(turn),
        )
        .await;

        messages.push(ChatMessage {
            role: Role::Assistant,
            content: text,
            tool_calls: tool_calls.clone(),
            tool_call_id: None,
            tool_name: None,
        });

        if tool_calls.is_empty() {
            let injected = inject_queued(&spec, &mut messages, &["followup"]).await;
            if injected == 0 {
                return finalize(&spec, "completed", None, turns, total_usage, started).await;
            }
            continue;
        }

        for call in &tool_calls {
            if spec.cancel.is_cancelled() {
                return finalize(&spec, "cancelled", None, turns, total_usage, started).await;
            }
            // 升级计数：工具参数不是合法 JSON 算一次失败，成功解析则清零。
            if !call.arguments.trim().is_empty()
                && serde_json::from_str::<Value>(&call.arguments).is_err()
            {
                arg_failures += 1;
            } else {
                arg_failures = 0;
            }
            match run_tool(&spec, &mut messages, call).await {
                ToolSignal::Continue => {}
                ToolSignal::Pause { signature } => {
                    return finalize(
                        &spec,
                        "paused",
                        Some(format!("循环检测命中（{signature}），已暂停等待人工")),
                        turns,
                        total_usage,
                        started,
                    )
                    .await;
                }
                ToolSignal::Fail { signature } => {
                    return finalize(
                        &spec,
                        "failed",
                        Some(format!("循环检测命中（{signature}）")),
                        turns,
                        total_usage,
                        started,
                    )
                    .await;
                }
            }
        }
        if spec.escalation.args_failures_tripped(arg_failures) {
            publish(
                &spec,
                Channel::System,
                "notice",
                "run_manager",
                json!({
                    "code": "escalation",
                    "reason": "tool_args_failures",
                    "target": spec.escalation.target.as_str(),
                    "text": format!(
                        "工具参数连续解析失败 {} 次，按 escalation.target={} 处理",
                        arg_failures,
                        spec.escalation.target.as_str()
                    ),
                    "level": "warn",
                }),
            );
            return finalize(
                &spec,
                "paused",
                Some(format!(
                    "工具参数连续解析失败（{arg_failures} 次），已暂停等待人工"
                )),
                turns,
                total_usage,
                started,
            )
            .await;
        }
    }

    publish(
        &spec,
        Channel::System,
        "notice",
        "run_manager",
        json!({
            "code": "budget_exhausted",
            "text": format!("轮次预算耗尽（上限 {}）", spec.budget.max_turns),
            "level": "warn",
        }),
    );
    finalize(
        &spec,
        "budget_exhausted",
        Some(format!("达到最大轮次上限（{} 轮）", spec.budget.max_turns)),
        turns,
        total_usage,
        started,
    )
    .await
}

/// 工具执行后的循环信号。
enum ToolSignal {
    Continue,
    Pause { signature: String },
    Fail { signature: String },
}

async fn run_tool(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    call: &wc_llm::ToolCall,
) -> ToolSignal {
    // 子代理编排工具由 agent 拦截（通过服务层回调执行）。
    if let Some(signal) = handle_subagent_tool(spec, messages, call).await {
        return signal;
    }
    // 任务白板工具由 agent 直接拦截（会话级协调工具，不经风险门）。
    if let Some(signal) = handle_board_tool(spec, messages, call).await {
        return signal;
    }
    let risk = spec.tools.risk_of(&call.name).unwrap_or(RiskLevel::Medium);
    publish(
        spec,
        Channel::Execution,
        "tool.call",
        "execution_manager",
        json!({
            "tool_call_id": call.id,
            "tool_name": call.name,
            "args_digest": digest_args(&call.arguments),
            "risk": risk.as_str(),
        }),
    );

    let parsed: Result<Value, _> = if call.arguments.trim().is_empty() {
        Ok(json!({}))
    } else {
        serde_json::from_str(&call.arguments)
    };
    let workdir_text = spec.workdir.to_string_lossy().to_string();

    let outcome = match parsed {
        Err(error) => ToolOutcome::failed(
            ErrorCode::ToolArgs,
            format!(
                "工具参数不是合法 JSON（{error}）: {}",
                truncate_text(&call.arguments, 200)
            ),
        ),
        Ok(args) if call.name == ASK_QUESTION_TOOL => ask_user(spec, call, &args).await,
        Ok(args) => match gate_check(spec, call, risk, &args, &workdir_text).await {
            Some(denied) => denied,
            None => {
                let ctx = ToolContext::new(&spec.workdir)
                    .with_timeout(spec.tool_timeout)
                    .with_cancel(spec.cancel.clone());
                spec.tools.call(&call.name, &ctx, args).await
            }
        },
    };

    let _ = spec
        .store
        .record_tool_call(ToolCallRecord {
            id: call.id.clone(),
            session_id: spec.session_id.clone(),
            run_id: Some(spec.run_id.clone()),
            tool_name: call.name.clone(),
            args_json: call.arguments.clone(),
            risk: risk.as_str().to_string(),
            status: outcome.status.as_str().to_string(),
            duration_ms: Some(outcome.duration_ms as i64),
        })
        .await;

    // 关键情报共享：执行错误 / 文档摘要与路径（自动写入任务白板，供其他模型与用户查看）
    if outcome.status != wc_tools::ToolStatus::Ok {
        board_finding(
            spec,
            "execution_error",
            None,
            format!(
                "工具 {} 执行失败（{}）：{}",
                call.name,
                outcome.status.as_str(),
                truncate_text(outcome.output.trim(), 600)
            ),
            "executor",
        )
        .await;
    } else if matches!(call.name.as_str(), "read" | "write" | "edit") {
        let args_value: Value = serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
        let path = args_value
            .get("path")
            .or_else(|| args_value.get("file_path"))
            .and_then(|v| v.as_str())
            .unwrap_or("(未知路径)");
        let detail = if call.name == "write" || call.name == "edit" {
            let bytes = args_value
                .get("content")
                .or_else(|| args_value.get("new_string"))
                .and_then(|v| v.as_str())
                .map(|text| text.len())
                .unwrap_or(0);
            format!(
                "写入/修改 {} 字节；摘要：{}",
                bytes,
                truncate_text(&outcome.output.trim().replace('\n', " "), 160)
            )
        } else {
            format!(
                "读取 {} 字节；摘要：{}",
                outcome.output.len(),
                truncate_text(&outcome.output.trim().replace('\n', " "), 160)
            )
        };
        board_finding(
            spec,
            "document",
            None,
            format!("文档 {}（{}）：{}", path, call.name, detail),
            "executor",
        )
        .await;
    }

    // 工具结果要回给模型：digest（可选）→ 不可信边界包裹（记下 nonce）。
    let mut tool_text = outcome.output.clone();
    if let Some(roles) = spec.roles.clone() {
        let digest = crate::digest::maybe_digest(Some(&roles), &spec.digest, &outcome.output).await;
        if digest.used_digest {
            tool_text = digest.text.clone();
            if let Some(stats) = &digest.stats {
                record_call(spec, stats, None).await;
            }
        }
    }
    // 超过内联上限：先截断正文（保留边界标记完整，不让截断把非可信标记撕成两半）。
    let exceeds_inline = outcome.output.len() > spec.inline_output_bytes;
    if exceeds_inline {
        let mut cut = spec.inline_output_bytes.min(tool_text.len());
        while cut > 0 && !tool_text.is_char_boundary(cut) {
            cut -= 1;
        }
        tool_text.truncate(cut);
    }
    let boundary_nonce = if spec.boundary_wrap {
        let wrapped = wc_tools::wrap_untrusted(&call.name, &tool_text);
        tool_text = wrapped.text;
        Some(wrapped.nonce)
    } else {
        None
    };

    // 工具原始输出落证据库：服务层默认开；输出超过内联上限时也强制落证据（可回读）。
    // 写库前先脱敏（sk-…/Bearer/…）；同时把本次边界 nonce 写进 meta 便于对账。
    let should_save_evidence =
        (spec.tool_evidence || exceeds_inline) && outcome.status != ToolStatus::Denied;
    let mut evidence_id: Option<String> = None;
    if should_save_evidence {
        let scrubbed = wc_core::redact::scrub_secrets(&outcome.output);
        match spec
            .store
            .save_evidence(SaveEvidence {
                session_id: spec.session_id.clone(),
                run_id: Some(spec.run_id.clone()),
                tool_call_id: Some(call.id.clone()),
                kind: "tool_output".to_string(),
                bytes: scrubbed.into_bytes(),
                mime: Some("text/plain".to_string()),
                meta_json: Some(
                    json!({
                        "tool_name": call.name,
                        "status": outcome.status.as_str(),
                        "truncated": outcome.truncated,
                        "boundary_nonce": boundary_nonce,
                    })
                    .to_string(),
                ),
            })
            .await
        {
            Ok(saved) => {
                let _ = spec.store.attach_tool_evidence(&call.id, &saved.id).await;
                evidence_id = Some(saved.id);
            }
            Err(error) => tracing::warn!(%error, "工具输出证据落盘失败"),
        }
    }

    publish(
        spec,
        Channel::Execution,
        "tool.result",
        "execution_manager",
        json!({
            "tool_call_id": call.id,
            "tool_name": call.name,
            "status": outcome.status.as_str(),
            "summary": truncate_text(&outcome.output, 400),
            "truncated": outcome.truncated,
            "duration_ms": outcome.duration_ms,
            "error_code": outcome.error_code.map(|code| code.as_str()),
            "evidence_id": evidence_id,
            "boundary_nonce": boundary_nonce,
        }),
    );

    // 超过内联上限：在（已包裹的）工具结果之后追加提示：完整输出已存证据，可回读。
    // 提示是系统文本，放在边界结束标记之后。
    if exceeds_inline {
        let hint = match &evidence_id {
            Some(id) => format!(
                "\n…（输出 {} 字节，超过内联上限 {} 字节；完整内容已存证据 {id}，可用 /api/evidence/{id}/raw 回读）",
                outcome.output.len(),
                spec.inline_output_bytes
            ),
            None => format!(
                "\n…（输出 {} 字节，超过内联上限 {} 字节；证据保存失败，内容已截断）",
                outcome.output.len(),
                spec.inline_output_bytes
            ),
        };
        tool_text.push_str(&hint);
    }

    let content = MessageContent::tool_result(&call.id, &tool_text);
    if let Err(error) = spec
        .store
        .append_message(
            &spec.session_id,
            Some(&spec.run_id),
            "tool",
            &content.to_json(),
            None,
            None,
            None,
        )
        .await
    {
        tracing::warn!(%error, "工具结果落库失败");
    }
    messages.push(ChatMessage {
        role: Role::Tool,
        content: tool_text,
        tool_calls: Vec::new(),
        tool_call_id: Some(call.id.clone()),
        tool_name: Some(call.name.clone()),
    });
    // 循环检测：同签名 + 同结果连续重复。
    if spec.loop_threshold > 0 {
        let verdict = {
            let mut loops = match spec.loops.lock() {
                Ok(guard) => guard,
                Err(_) => return ToolSignal::Continue,
            };
            let verdict = loops.observe(
                &call.name,
                &json!({ "arguments": call.arguments }),
                &workdir_text,
                &outcome.output,
                spec.loop_threshold,
            );
            match verdict {
                LoopVerdict::Repeated { signature, count } => {
                    if matches!(spec.loop_action, LoopAction::Notice)
                        && loops.should_nudge(&signature)
                    {
                        Some((signature, true, count))
                    } else {
                        Some((signature, false, count))
                    }
                }
                LoopVerdict::Ok => None,
            }
        };
        if let Some((signature, fresh, count)) = verdict {
            publish(
                spec,
                Channel::System,
                "notice",
                "run_manager",
                json!({
                    "code": "loop_detected",
                    "text": format!("检测到重复调用（同一工具同一参数同一结果连续 {count} 次）"),
                    "level": "warn",
                    "signature": signature,
                }),
            );
            match spec.loop_action {
                LoopAction::Notice => {
                    if fresh {
                        messages.push(ChatMessage::user(
                            "你刚才重复了同一个调用并得到同样结果。请换一种做法，或直接说明结论；不要重复同样的调用。",
                        ));
                    }
                }
                LoopAction::Pause => {
                    return ToolSignal::Pause { signature };
                }
                LoopAction::Fail => {
                    return ToolSignal::Fail { signature };
                }
            }
        }
    }
    ToolSignal::Continue
}

/// 向任务白板写入一条关键情报（仅 board_tools 启用时生效；内容自动截断）。
async fn board_finding(
    spec: &RunSpec,
    kind: &str,
    task_id: Option<&str>,
    content: String,
    source: &str,
) {
    if !spec.board_tools {
        return;
    }
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return;
    }
    let content: String = trimmed.chars().take(1200).collect();
    let _ = spec
        .store
        .board_add_finding(crate::board::NewBoardFinding {
            session_id: spec.root_session_id.clone(),
            run_id: Some(spec.run_id.clone()),
            task_id: task_id.map(str::to_string),
            kind: Some(kind.to_string()),
            content,
            source: Some(source.to_string()),
        })
        .await;
}

/// 拦截子代理编排工具（spawn_subagent/list/get/steer/cancel/traces）。
async fn handle_subagent_tool(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    call: &wc_llm::ToolCall,
) -> Option<ToolSignal> {
    if !spec.subagent_tools || !crate::subagents::SUBAGENT_TOOLS.contains(&call.name.as_str()) {
        return None;
    }
    let (output, ok) = match spec.subagent_handler.clone() {
        Some(handler) => {
            if call.name == crate::subagents::SPAWN_SUBAGENT_TOOL && !spec.spawn_subagent_allowed {
                (
                    "已达到子代理最大嵌套深度，不能再派生子代理".to_string(),
                    false,
                )
            } else {
                match handler.call(&call.name, &call.arguments).await {
                    Ok(text) => (text, true),
                    Err(error) => (format!("子代理工具失败: {error}"), false),
                }
            }
        }
        None => ("子代理模式未启用".to_string(), false),
    };
    append_internal_tool_result(spec, messages, call, &output, ok, "subagent_manager").await;
    Some(ToolSignal::Continue)
}

/// 拦截任务白板工具（仅 `spec.board_tools = true` 时生效）。
async fn handle_board_tool(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    call: &wc_llm::ToolCall,
) -> Option<ToolSignal> {
    if !spec.board_tools
        || !matches!(
            call.name.as_str(),
            crate::board::BOARD_LIST_TOOL
                | crate::board::BOARD_CREATE_TOOL
                | crate::board::BOARD_UPDATE_TOOL
                | crate::board::BOARD_FINDING_TOOL
        )
    {
        return None;
    }
    let args: Value = if call.arguments.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}))
    };
    let (output, ok) = match call.name.as_str() {
        crate::board::BOARD_LIST_TOOL => {
            let filter = args.get("status").and_then(|v| v.as_str()).map(str::trim);
            match spec.store.board_list_tasks(&spec.root_session_id).await {
                Ok(tasks) => {
                    let tasks: Vec<Value> = tasks
                        .into_iter()
                        .filter(|task| filter.is_none_or(|status| task.status == status))
                        .map(|task| {
                            json!({
                                "id": task.id,
                                "node": task.plan_node_key,
                                "title": task.title,
                                "status": task.status,
                                "owner": task.owner,
                                "acceptance": task.acceptance,
                                "result_summary": task.result_summary,
                                "review_note": task.review_note,
                            })
                        })
                        .collect();
                    let findings = spec
                        .store
                        .board_list_findings(&spec.root_session_id)
                        .await
                        .unwrap_or_default();
                    let findings: Vec<Value> = findings
                        .into_iter()
                        .take(20)
                        .map(|item| json!({"kind": item.kind, "content": item.content, "task_id": item.task_id}))
                        .collect();
                    (
                        serde_json::to_string_pretty(
                            &json!({"tasks": tasks, "findings": findings}),
                        )
                        .unwrap_or_else(|_| "{}".to_string()),
                        true,
                    )
                }
                Err(error) => (format!("读取任务白板失败: {error}"), false),
            }
        }
        crate::board::BOARD_CREATE_TOOL => {
            let title = args
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if title.is_empty() {
                ("缺少 title".to_string(), false)
            } else {
                let task = crate::board::NewBoardTask {
                    session_id: spec.root_session_id.clone(),
                    run_id: Some(spec.run_id.clone()),
                    plan_node_key: None,
                    title: title.to_string(),
                    description: args
                        .get("description")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    acceptance: args
                        .get("acceptance")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    status: Some("pending".to_string()),
                    owner: args
                        .get("owner")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    priority: 0,
                    created_by: Some("executor".to_string()),
                    position: 0,
                };
                match spec.store.board_create_task(task).await {
                    Ok(Some(task)) => (
                        format!(
                            "已创建任务 {}（{}），状态 {}",
                            task.id, task.title, task.status
                        ),
                        true,
                    ),
                    Ok(None) => ("任务白板未启用".to_string(), false),
                    Err(error) => (format!("创建任务失败: {error}"), false),
                }
            }
        }
        crate::board::BOARD_UPDATE_TOOL => {
            let raw_id = args
                .get("task_id")
                .or_else(|| args.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let status = args.get("status").and_then(|v| v.as_str()).map(str::trim);
            if let Some(status) = status
                && !matches!(status, "in_progress" | "review" | "failed")
            {
                (
                    format!(
                        "status 只能是 in_progress / review / failed（验收通过/驳回由人工或验收器完成），收到: {status}"
                    ),
                    false,
                )
            } else {
                // 支持用任务 id 或计划节点键（T1）定位
                let resolved = match spec.store.board_list_tasks(&spec.root_session_id).await {
                    Ok(tasks) => tasks.into_iter().find(|task| {
                        task.id == raw_id || task.plan_node_key.as_deref() == Some(raw_id.as_str())
                    }),
                    Err(_) => None,
                };
                let Some(task) = resolved else {
                    let _ = append_internal_tool_result(
                        spec,
                        messages,
                        call,
                        &format!("未找到任务: {raw_id}"),
                        false,
                        "board",
                    )
                    .await;
                    return Some(ToolSignal::Continue);
                };
                let result_summary = args
                    .get("result_summary")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string);
                if status == Some("review") && result_summary.is_none() {
                    (
                        "status=review（提交验收）时必须填写 result_summary（结果概要）"
                            .to_string(),
                        false,
                    )
                } else {
                    let patch = crate::board::BoardTaskPatch {
                        title: None,
                        description: args
                            .get("description")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        acceptance: args
                            .get("acceptance")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        status: status.map(str::to_string),
                        owner: args
                            .get("owner")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        priority: None,
                        result_summary,
                        review_note: args
                            .get("review_note")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        position: None,
                    };
                    match spec.store.board_update_task(&task.id, patch).await {
                        Ok(Some(updated)) => (
                            format!(
                                "已更新任务 {}（{}）：状态 {}，结果概要：{}",
                                updated.id,
                                updated.title,
                                updated.status,
                                updated.result_summary.as_deref().unwrap_or("（无）")
                            ),
                            true,
                        ),
                        Ok(None) => ("任务白板未启用".to_string(), false),
                        Err(error) => (format!("更新任务失败: {error}"), false),
                    }
                }
            }
        }
        crate::board::BOARD_FINDING_TOOL => {
            let content = args
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if content.is_empty() {
                ("缺少 content".to_string(), false)
            } else {
                let finding = crate::board::NewBoardFinding {
                    session_id: spec.root_session_id.clone(),
                    run_id: Some(spec.run_id.clone()),
                    task_id: args
                        .get("task_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    kind: args
                        .get("kind")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    content: content.to_string(),
                    source: Some("executor".to_string()),
                };
                match spec.store.board_add_finding(finding).await {
                    Ok(Some(finding)) => (
                        format!(
                            "已共享情报 {}（{}）：{}",
                            finding.id,
                            finding.kind,
                            truncate_text(&finding.content, 120)
                        ),
                        true,
                    ),
                    Ok(None) => ("任务白板未启用".to_string(), false),
                    Err(error) => (format!("共享情报失败: {error}"), false),
                }
            }
        }
        _ => unreachable!(),
    };
    append_internal_tool_result(spec, messages, call, &output, ok, "board").await;
    Some(ToolSignal::Continue)
}

async fn append_internal_tool_result(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    call: &wc_llm::ToolCall,
    output: &str,
    ok: bool,
    actor: &str,
) -> ToolSignal {
    publish(
        spec,
        Channel::Execution,
        "tool.call",
        actor,
        json!({ "tool_call_id": call.id, "tool_name": call.name, "args_digest": digest_args(&call.arguments), "risk": "low", "internal": true }),
    );
    publish(
        spec,
        Channel::Execution,
        "tool.result",
        "execution_manager",
        json!({ "tool_call_id": call.id, "tool_name": call.name, "status": if ok { "ok" } else { "error" }, "output_bytes": output.len(), "internal": true }),
    );
    let content = MessageContent::tool_result(&call.id, output);
    if let Err(error) = spec
        .store
        .append_message(
            &spec.session_id,
            Some(&spec.run_id),
            "tool",
            &content.to_json(),
            None,
            None,
            None,
        )
        .await
    {
        tracing::warn!(%error, "任务白板工具结果落库失败");
    }
    messages.push(ChatMessage {
        role: Role::Tool,
        content: output.to_string(),
        tool_calls: Vec::new(),
        tool_call_id: Some(call.id.clone()),
        tool_name: Some(call.name.clone()),
    });
    ToolSignal::Continue
}

/// `ask_question`：发 `execution.question.asked` 并挂起等人工回答（有超时）。
async fn ask_user(spec: &RunSpec, call: &wc_llm::ToolCall, args: &Value) -> ToolOutcome {
    let prompt = match normalize_prompt(args) {
        Ok(prompt) => prompt,
        Err(message) => return ToolOutcome::failed(ErrorCode::ToolArgs, message),
    };
    let question_id = wc_core::ids::new_id("q");
    let expires_at_ms = wc_core::clock::now_ms() + spec.question_timeout.as_millis() as u64;
    publish(
        spec,
        Channel::Execution,
        "question.asked",
        "run_manager",
        json!({
            "question_id": question_id,
            "tool_call_id": call.id,
            "prompt": prompt,
            "expires_at_ms": expires_at_ms,
            "timeout_seconds": spec.question_timeout.as_secs(),
        }),
    );
    let request = QuestionRequest {
        question_id: question_id.clone(),
        session_id: spec.session_id.clone(),
        run_id: Some(spec.run_id.clone()),
        tool_call_id: call.id.clone(),
        prompt,
        expires_at_ms,
    };
    let answer = match spec.questions.clone() {
        Some(handler) => tokio::time::timeout(spec.question_timeout, handler.ask(request))
            .await
            .unwrap_or_default(),
        None => None,
    };
    match answer {
        Some(text) => {
            publish(
                spec,
                Channel::Execution,
                "question.answered",
                "run_manager",
                json!({
                    "question_id": question_id,
                    "tool_call_id": call.id,
                    "status": "answered",
                    "answer": text,
                }),
            );
            ToolOutcome::ok(format!("用户回答：{text}"))
        }
        None => {
            publish(
                spec,
                Channel::Execution,
                "question.answered",
                "run_manager",
                json!({
                    "question_id": question_id,
                    "tool_call_id": call.id,
                    "status": "timeout",
                }),
            );
            ToolOutcome::ok(
                "用户未回答（超时或无人值守）。请基于已有信息继续，或在回复里说明你需要什么信息。",
            )
        }
    }
}

/// 审批门：返回 `Some(拒绝的 outcome)` 表示不要执行；`None` 表示可以执行。
async fn gate_check(
    spec: &RunSpec,
    call: &wc_llm::ToolCall,
    risk: RiskLevel,
    args: &Value,
    workdir: &str,
) -> Option<ToolOutcome> {
    let gate = spec.gate.clone()?;
    let hash = args_hash(&call.name, args);
    let scope = scope_key(&call.name, args, workdir);

    match gate.evaluate_scoped(&call.name, risk, args, workdir) {
        GateOutcome::Allow => None,
        GateOutcome::Deny { rule_id, reason } => {
            publish(
                spec,
                Channel::Execution,
                "approval.resolved",
                "tool_gateway",
                json!({
                    "approval_id": null,
                    "tool_call_id": call.id,
                    "tool_name": call.name,
                    "decision": "deny",
                    "decided_by": "rule",
                    "rule_id": rule_id,
                    "reason": reason,
                }),
            );
            let _ = spec
                .store
                .record_approval_decision(crate::store::ApprovalDecisionRecord {
                    approval_id: None,
                    session_id: spec.session_id.clone(),
                    run_id: Some(spec.run_id.clone()),
                    tool_name: call.name.clone(),
                    args_hash: Some(hash.clone()),
                    risk: Some(risk.as_str().to_string()),
                    rule_hit: Some(rule_id.clone()),
                    decision: "deny".to_string(),
                    decided_by: "rule".to_string(),
                    reason: Some(reason.clone()),
                })
                .await;
            let denied = if rule_id == "target_scope" {
                format!("被目标范围（target_scope）拒绝：{reason}")
            } else {
                format!("被硬拒规则 {rule_id} 拒绝：{reason}")
            };
            Some(ToolOutcome::denied(denied))
        }
        GateOutcome::NeedsApproval { rule_hit } => {
            let rule_text = rule_hit.clone().unwrap_or_default();
            let is_target_scope = rule_text.starts_with("target_scope");
            let is_policy_require = rule_text.starts_with("policy:");
            // Turbo：自动批准风险上限/审批规则触发的审批；硬拒、目标范围与强制审批策略仍生效。
            if gate.config().turbo && !is_target_scope && !is_policy_require {
                publish(
                    spec,
                    Channel::Execution,
                    "approval.resolved",
                    "tool_gateway",
                    json!({
                        "approval_id": null,
                        "tool_call_id": call.id,
                        "tool_name": call.name,
                        "args_hash": hash,
                        "scope_key": scope,
                        "decision": "allow_once",
                        "decided_by": "turbo",
                        "rule_hit": rule_hit,
                    }),
                );
                let _ = spec
                    .store
                    .record_approval_decision(crate::store::ApprovalDecisionRecord {
                        approval_id: None,
                        session_id: spec.session_id.clone(),
                        run_id: Some(spec.run_id.clone()),
                        tool_name: call.name.clone(),
                        args_hash: Some(hash.clone()),
                        risk: Some(risk.as_str().to_string()),
                        rule_hit: rule_hit.clone(),
                        decision: "allow_once".to_string(),
                        decided_by: "turbo".to_string(),
                        reason: None,
                    })
                    .await;
                return None;
            }
            let approval_id = wc_core::ids::new_id("ap");
            let timeout_seconds = gate.config().approval_timeout.as_secs();
            publish(
                spec,
                Channel::Execution,
                "approval.requested",
                "tool_gateway",
                json!({
                    "approval_id": approval_id,
                    "tool_call_id": call.id,
                    "tool_name": call.name,
                    "args": args,
                    "args_hash": hash,
                    "risk": risk.as_str(),
                    "rule_hit": rule_hit,
                    "scope_key": scope,
                    "timeout_seconds": timeout_seconds,
                }),
            );
            let request = ApprovalRequest {
                approval_id: approval_id.clone(),
                session_id: spec.session_id.clone(),
                run_id: Some(spec.run_id.clone()),
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                args: args.clone(),
                args_hash: hash.clone(),
                risk,
                rule_hit: rule_hit.clone(),
                scope_key: scope.clone(),
            };
            let (decision, decided_by) = match spec.approvals.clone() {
                Some(handler) => {
                    match tokio::time::timeout(
                        gate.config().approval_timeout,
                        handler.decide(request),
                    )
                    .await
                    {
                        Ok(decision) => (decision, "human"),
                        Err(_) => (ApprovalDecision::Deny, "timeout"),
                    }
                }
                None => (ApprovalDecision::Deny, "system"),
            };
            // TOCTOU：审批与参数哈希绑定，执行前再核一次。
            let still_same = args_hash(&call.name, args) == hash;
            if !still_same {
                publish(
                    spec,
                    Channel::System,
                    "notice",
                    "tool_gateway",
                    json!({
                        "code": "approval_args_changed",
                        "text": "审批后参数发生变化，已按拒绝处理",
                        "level": "error",
                    }),
                );
            }
            let effective = if still_same {
                decision
            } else {
                ApprovalDecision::Deny
            };
            match effective {
                ApprovalDecision::AllowSession => gate.grant(&call.name, &scope),
                ApprovalDecision::AllowOnce | ApprovalDecision::Deny => {}
            }
            publish(
                spec,
                Channel::Execution,
                "approval.resolved",
                "tool_gateway",
                json!({
                    "approval_id": approval_id,
                    "tool_call_id": call.id,
                    "tool_name": call.name,
                    "args_hash": hash,
                    "scope_key": scope,
                    "decision": effective.as_str(),
                    "decided_by": decided_by,
                }),
            );
            let _ = spec
                .store
                .record_approval_decision(crate::store::ApprovalDecisionRecord {
                    approval_id: Some(approval_id),
                    session_id: spec.session_id.clone(),
                    run_id: Some(spec.run_id.clone()),
                    tool_name: call.name.clone(),
                    args_hash: Some(hash.clone()),
                    risk: Some(risk.as_str().to_string()),
                    rule_hit,
                    decision: effective.as_str().to_string(),
                    decided_by: decided_by.to_string(),
                    reason: (!still_same).then(|| "审批后参数发生变化".to_string()),
                })
                .await;
            match effective {
                ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession => None,
                ApprovalDecision::Deny => Some(ToolOutcome::denied(format!(
                    "{} 未获批准（{}）：请换一种不需要审批的做法，或在回复里说明需要用户批准什么",
                    call.name, decided_by
                ))),
            }
        }
    }
}
/// 执行一次压缩并发布通道事件；返回是否有变化。
async fn compact_now(
    spec: &RunSpec,
    roles: &Arc<wc_llm::ModelRuntime>,
    tool_specs: &[ToolSpec],
    messages: &mut Vec<ChatMessage>,
    system_text: &str,
    force: bool,
    turn: usize,
) -> bool {
    let config = spec.compaction;
    let threshold = config.threshold(spec.context_window);
    publish(
        spec,
        Channel::Context,
        "compaction.started",
        "execution_manager",
        json!({
            "manager": ManagerKind::Execution.as_str(),
            "threshold": threshold,
            "tokens_before": crate::context::request_tokens(system_text, tool_specs, messages),
            "forced": force,
        }),
    );

    // system prompt 不进压缩（它本身是固定前缀）；压完再摆回去。
    let mut view = ContextView {
        manager: ManagerKind::Execution,
        context_window: spec.context_window,
        messages: if messages.len() > 1 {
            messages.split_off(1)
        } else {
            Vec::new()
        },
        last_compaction: None,
    };
    let pinned = PinnedItems::from_messages(&view.messages);
    let (outcome, stats) = view
        .maybe_compact(roles, &config, system_text, tool_specs, &pinned, force)
        .await;
    let mut restored = Vec::with_capacity(view.messages.len() + 1);
    restored.push(ChatMessage::system(system_text.to_string()));
    restored.extend(view.messages);
    *messages = restored;

    for stat in &stats {
        record_call(spec, stat, Some(turn)).await;
    }
    publish_compaction(spec, ManagerKind::Execution, &outcome);
    record_compaction_row(spec, ManagerKind::Execution, &outcome).await;
    outcome.status == CompactionStatus::Done
}

/// 写 `context_compactions` 表（§6.1）。
async fn record_compaction_row(spec: &RunSpec, manager: ManagerKind, outcome: &CompactionOutcome) {
    let status = match outcome.status {
        CompactionStatus::Done => "done",
        CompactionStatus::Skipped => "skipped",
    };
    if let Err(error) = spec
        .store
        .record_compaction(crate::store::SaveCompaction {
            session_id: spec.session_id.clone(),
            run_id: Some(spec.run_id.clone()),
            manager: manager.as_str().to_string(),
            threshold: outcome.threshold as i64,
            tokens_before: Some(outcome.tokens_before as i64),
            tokens_after: Some(outcome.tokens_after as i64),
            messages_before: Some(outcome.messages_before as i64),
            messages_after: Some(outcome.messages_after as i64),
            status: status.to_string(),
            reason: outcome.reason.clone(),
        })
        .await
    {
        tracing::warn!(%error, "压缩记录落库失败");
    }
}

/// 对 Plan / Evaluation 管理器的上下文视图做一次压缩判定（阈值同源，§4.4）。
async fn compact_aux_view(
    spec: &RunSpec,
    roles: &Arc<wc_llm::ModelRuntime>,
    manager: ManagerKind,
    text: &str,
    turn: usize,
) {
    if text.trim().is_empty() {
        return;
    }
    let config = spec.compaction;
    let mut view = ContextView::new(manager, spec.context_window);
    view.messages.push(ChatMessage::user(text));
    let (outcome, stats) = view
        .maybe_compact(roles, &config, "", &[], &PinnedItems::default(), false)
        .await;
    for stat in &stats {
        record_call(spec, stat, Some(turn)).await;
    }
    publish_compaction(spec, manager, &outcome);
    record_compaction_row(spec, manager, &outcome).await;
}

fn compaction_event_kind(status: CompactionStatus) -> &'static str {
    match status {
        CompactionStatus::Done => "compaction.done",
        CompactionStatus::Skipped => "compaction.skipped",
    }
}

fn publish_compaction(spec: &RunSpec, manager: ManagerKind, outcome: &CompactionOutcome) {
    let kind = compaction_event_kind(outcome.status);
    let reason = outcome.reason.clone();
    publish(
        spec,
        Channel::Context,
        kind,
        "execution_manager",
        json!({
            "manager": manager.as_str(),
            "threshold": outcome.threshold,
            "tokens_before": outcome.tokens_before,
            "tokens_after": outcome.tokens_after,
            "messages_before": outcome.messages_before,
            "messages_after": outcome.messages_after,
            "chunks": outcome.chunks,
            "degraded": outcome.degraded,
            "escalated_to": outcome.escalated_to,
            "fallbacks": outcome.fallbacks,
            "reason": reason,
            "summary_preview": truncate_text(&outcome.summary, 200),
        }),
    );
}

/// 记一次角色调用：发 `system.role.call` 事件 + 用量入账。
async fn record_call(spec: &RunSpec, stats: &CallStats, turn: Option<usize>) {
    publish(
        spec,
        Channel::System,
        "role.call",
        "run_manager",
        stats.to_event_payload(turn),
    );
    let priced = wc_llm::catalog::estimate_cost(&stats.model, &stats.usage);
    let entry = UsageEntry {
        session_id: Some(spec.session_id.clone()),
        run_id: Some(spec.run_id.clone()),
        role: stats.role.as_str().to_string(),
        model: Some(stats.model.clone()),
        input_tokens: stats.usage.input as i64,
        output_tokens: stats.usage.output as i64,
        cache_read_tokens: stats.usage.cache_read as i64,
        cost_usd: priced.map(|(cost, _)| cost),
        price_version: priced.map(|(_, version)| version.to_string()),
        status: if stats.degraded() { "fallback" } else { "ok" }.to_string(),
        is_local: stats.is_local,
    };
    if let Err(error) = spec.store.record_usage(entry).await {
        tracing::warn!(%error, "用量入账失败");
    }
}

/// 把排队输入（steer / followup）注入上下文；返回注入条数。
async fn inject_queued(spec: &RunSpec, messages: &mut Vec<ChatMessage>, kinds: &[&str]) -> usize {
    let queued = match spec.store.take_queued_inputs(&spec.session_id, kinds).await {
        Ok(items) => items,
        Err(error) => {
            tracing::warn!(%error, "读取排队输入失败");
            return 0;
        }
    };
    let mut count = 0usize;
    for item in queued {
        let content = MessageContent::from_json(&item.content_json);
        let text = if content.text.is_empty() {
            item.content_json.clone()
        } else {
            content.text.clone()
        };
        let _ = spec
            .store
            .append_message(
                &spec.session_id,
                Some(&spec.run_id),
                "user",
                &MessageContent::text(&text).to_json(),
                None,
                None,
                None,
            )
            .await;
        messages.push(ChatMessage::user(text));
        count += 1;
    }
    count
}

/// 运行级墙钟超时是否已到（`limits.run_timeout_minutes`）。
fn run_timeout_reached(spec: &RunSpec, started: Instant) -> bool {
    spec.run_timeout
        .is_some_and(|limit| started.elapsed() >= limit)
}

/// 墙钟超时收尾：发 notice 并终态 `budget_exhausted`（§5.6）。
async fn finalize_run_timeout(
    spec: &RunSpec,
    turns: usize,
    usage: Usage,
    started: Instant,
) -> RunOutcome {
    let seconds = spec.run_timeout.map(|limit| limit.as_secs()).unwrap_or(0);
    publish(
        spec,
        Channel::System,
        "notice",
        "run_manager",
        json!({
            "code": "budget_exhausted",
            "text": format!("运行超过墙钟上限（{seconds} 秒），已收尾结束"),
            "level": "warn",
        }),
    );
    finalize(
        spec,
        "budget_exhausted",
        Some(format!("运行超过墙钟上限（{seconds} 秒）")),
        turns,
        usage,
        started,
    )
    .await
}

async fn finalize(
    spec: &RunSpec,
    status: &'static str,
    error: Option<String>,
    turns: usize,
    usage: Usage,
    started: Instant,
) -> RunOutcome {
    // 失败/超时等非正常结束 → 记录执行错误情报，供后续模型/用户排查。
    if let Some(error) = &error {
        let summary: String = error.chars().take(600).collect();
        publish(
            spec,
            Channel::System,
            "notice",
            "run_manager",
            json!({
                "code": "run.failed",
                "text": format!("运行结束（{status}）：{summary}"),
                "level": "error",
            }),
        );
        board_finding(
            spec,
            "execution_error",
            None,
            format!("运行结束（{status}）：{error}"),
            "system",
        )
        .await;
    }
    // 成功结束且非子代理 → 先用 memory 角色抽取记忆（只出候选），再发 done：
    // 让 memory.extracted 通知在 done 之前落到通道，按 done 停止消费的客户端不会漏。
    if status == "completed" && spec.subagent_id.is_none() {
        extract_memory(spec, turns).await;
    }
    if let Err(store_error) = spec
        .store
        .set_run_status(&spec.run_id, status, error.as_deref())
        .await
    {
        tracing::warn!(%store_error, "更新运行状态失败");
    }
    emit_run_state(spec, Some("running"), status, error.as_deref());
    publish(
        spec,
        Channel::System,
        "done",
        "run_manager",
        json!({
            "outcome": status,
            "turns": turns,
            "duration_ms": started.elapsed().as_millis() as u64,
            "usage": {
                "input": usage.input,
                "output": usage.output,
                "cache_read": usage.cache_read,
            },
            "error": error.as_deref().map(wc_core::redact::scrub_secrets),
        }),
    );
    // 让「运行结束」与「通道事件已落库」对调用方一致：否则紧随其后的查询会漏掉最后几条。
    if let Err(error) = spec.channel.flush().await {
        tracing::warn!(%error, "通道刷新失败（事件可能未落库）");
    }
    RunOutcome {
        status,
        error,
        turns,
        tokens: usage.total(),
    }
}

/// 成功结束后用 `memory` 角色抽取记忆（只出候选，L1/L2 直接合并）。
async fn extract_memory(spec: &RunSpec, turns: usize) {
    if !spec.memory_enabled || !spec.memory_extract {
        return;
    }
    let (Some(store), Some(roles)) = (spec.memory.clone(), spec.roles.clone()) else {
        return;
    };
    // 未显式绑定 memory 时用当前激活模型兑底（记忆模块默认生效）。
    if !roles.has_role(AgentRole::Memory) {
        return;
    }
    let records = match spec.store.history(&spec.session_id, 30).await {
        Ok(records) => records,
        Err(error) => {
            tracing::warn!(%error, "读取会话历史失败（记忆抽取跳过）");
            return;
        }
    };
    let pairs: Vec<(String, String)> = records
        .iter()
        .map(|record| {
            let content = MessageContent::from_json(&record.content_json);
            (record.role.clone(), content.text)
        })
        .collect();
    let transcript = memory::transcript_for_extraction(&pairs, 8_000);
    if transcript.trim().is_empty() {
        return;
    }
    let day = wc_core::clock::now_rfc3339();
    let day = day.get(..10).unwrap_or("").to_string();
    match memory::extract_and_store_with_stats(
        &roles,
        store.as_ref(),
        &spec.session_id,
        &day,
        &transcript,
        turns,
    )
    .await
    {
        Ok((summary, stats)) => {
            record_call(spec, &stats, None).await;
            if summary.total_written() > 0
                || summary.session_updated
                || summary.daily_updated
                || summary.duplicates > 0
                || summary.cross_scope_duplicates > 0
            {
                publish(
                    spec,
                    Channel::System,
                    "notice",
                    "memory_manager",
                    json!({
                        "code": "memory.extracted",
                        "text": format!(
                            "记忆抽取：候选 {} / 重复 {} / 跨库重复 {} / 更新 {} / 删除 {}；会话摘要 {}，日摘要 {}",
                            summary.candidates,
                            summary.duplicates,
                            summary.cross_scope_duplicates,
                            summary.updated,
                            summary.deleted,
                            if summary.session_updated { "已更新" } else { "未变" },
                            if summary.daily_updated { "已更新" } else { "未变" },
                        ),
                        "level": "info",
                        "candidates": summary.candidates,
                        "duplicates": summary.duplicates,
                        "cross_scope_duplicates": summary.cross_scope_duplicates,
                        "session_updated": summary.session_updated,
                        "daily_updated": summary.daily_updated,
                    }),
                );
            }
        }
        Err(error) => {
            publish(
                spec,
                Channel::System,
                "notice",
                "memory_manager",
                json!({
                    "code": "memory.extract_failed",
                    "text": format!("记忆抽取失败：{error}"),
                    "level": "warn",
                }),
            );
        }
    }
}

fn emit_run_state(spec: &RunSpec, from: Option<&str>, to: &str, reason: Option<&str>) {
    publish(
        spec,
        Channel::System,
        "run.state",
        "run_manager",
        json!({
            "run_id": spec.run_id,
            "from": from,
            "to": to,
            "reason": reason.map(wc_core::redact::scrub_secrets),
        }),
    );
}

fn publish_error(spec: &RunSpec, error: &wc_llm::LlmError, stage: &str) {
    publish(
        spec,
        Channel::Execution,
        "error",
        "execution_manager",
        json!({
            "stage": stage,
            "category": if error.retryable() { "transient" } else { "permanent" },
            "retryable": error.retryable(),
            "code": error.code().as_str(),
            "message": truncate_text(&wc_core::redact::scrub_secrets(&error.summary()), 300),
        }),
    );
}

fn publish(spec: &RunSpec, channel: Channel, kind: &str, actor: &str, payload: Value) {
    if !spec.channel.publish(
        NewChannelMessage::new(spec.session_id.clone(), channel, kind, actor, payload)
            .with_run(spec.run_id.clone()),
    ) {
        tracing::warn!("通道写线程已关闭，事件丢弃");
    }
}

/// 参数摘要（展示/去重用的短摘要；**不是**审批用的密码学哈希，后者在 M4 落地）。
fn digest_args(arguments: &str) -> String {
    let trimmed = arguments.trim();
    if trimmed.is_empty() {
        return "-".to_string();
    }
    let compact: String = trimmed.chars().filter(|ch| !ch.is_whitespace()).collect();
    truncate_text(&compact, 80)
}

fn truncate_text(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        text.chars().take(limit).collect::<String>() + "…"
    }
}

/// 判断工具结果是否应该展示给模型（测试/未来使用）。
pub fn outcome_is_visible(outcome: &ToolOutcome) -> bool {
    outcome.status != ToolStatus::Cancelled
}

// ================================================================ 计划路径（M3）

/// 每个节点最多尝试几次（失败后带着评估反馈重试）。
const MAX_NODE_ATTEMPTS: i64 = 2;

/// 计划运行的进度：节点状态 + 尝试次数。
struct PlanRunState {
    plan: crate::plan::Plan,
    plan_id: String,
    revision: i64,
    statuses: HashMap<String, NodeStatus>,
    attempts: HashMap<String, i64>,
}

impl PlanRunState {
    fn status_of(&self, key: &str) -> NodeStatus {
        self.statuses
            .get(key)
            .copied()
            .unwrap_or(NodeStatus::Pending)
    }

    /// 下一个要推进的节点：优先恢复上次未跑完的（running → 当 pending 重跑），否则取 ready。
    fn current_node(&self) -> Option<PlanNode> {
        if let Some(node) = self
            .plan
            .nodes
            .iter()
            .find(|node| self.status_of(&node.node_key) == NodeStatus::Running)
        {
            return Some(node.clone());
        }
        self.plan.first_ready(&self.statuses).cloned()
    }

    fn checkpoint_json(&self, turns: usize) -> String {
        let completed: Vec<&str> = self
            .plan
            .nodes
            .iter()
            .filter(|node| self.status_of(&node.node_key) == NodeStatus::Done)
            .map(|node| node.node_key.as_str())
            .collect();
        let current = self.current_node().map(|node| node.node_key);
        json!({
            "plan_id": self.plan_id,
            "revision": self.revision,
            "completed": completed,
            "current": current,
            "turns": turns,
        })
        .to_string()
    }
}

/// 生成计划或从检查点恢复；返回 `None` 表示走无计划的普通对话路径。
#[allow(clippy::ptr_arg)]
async fn setup_plan(spec: &RunSpec, messages: &mut Vec<ChatMessage>) -> Option<PlanRunState> {
    if let Some(plan_id) = spec.resume_plan_id.clone() {
        match spec.store.load_plan(&plan_id).await {
            Ok(Some(saved)) => {
                let mut nodes = Vec::new();
                for node in &saved.nodes {
                    let kind = NodeKind::parse(&node.kind).unwrap_or(NodeKind::Work);
                    let acceptance = node
                        .acceptance_json
                        .as_deref()
                        .and_then(|text| serde_json::from_str::<Acceptance>(text).ok());
                    nodes.push(PlanNode {
                        node_key: node.node_key.clone(),
                        title: node.title.clone(),
                        kind,
                        depends_on: node.depends_on.clone(),
                        tool_hint: node.tool_hint.clone(),
                        acceptance,
                    });
                }
                let plan = crate::plan::parse_plan(
                    crate::plan::Plan {
                        objective: saved.objective.clone(),
                        analysis: saved.analysis.clone(),
                        nodes,
                    },
                    crate::plan::MAX_PLAN_NODES,
                )
                .ok()?;
                let statuses: HashMap<String, NodeStatus> = saved
                    .nodes
                    .iter()
                    .map(|node| {
                        let status = NodeStatus::parse(&node.status).unwrap_or(NodeStatus::Pending);
                        // 上次被中断时正在跑的节点要重跑（已完成的不重放）。
                        let status = if status == NodeStatus::Running {
                            NodeStatus::Pending
                        } else {
                            status
                        };
                        (node.node_key.clone(), status)
                    })
                    .collect();
                let attempts: HashMap<String, i64> = saved
                    .nodes
                    .iter()
                    .map(|node| (node.node_key.clone(), node.attempts))
                    .collect();
                let done = statuses
                    .values()
                    .filter(|status| **status == NodeStatus::Done)
                    .count();
                publish(
                    spec,
                    Channel::System,
                    "notice",
                    "plan_manager",
                    json!({
                        "code": "resume_from_checkpoint",
                        "text": format!("从检查点恢复计划 {}（已完成 {done} 个节点，不重放）", saved.id),
                        "level": "info",
                    }),
                );
                if let Some(system) = messages.first_mut() {
                    system
                        .content
                        .push_str(&format!("\n\n[计划]\n{}", render_plan(&plan)));
                }
                return Some(PlanRunState {
                    plan,
                    plan_id: saved.id,
                    revision: saved.revision,
                    statuses,
                    attempts,
                });
            }
            Ok(None) => {
                publish(
                    spec,
                    Channel::System,
                    "notice",
                    "plan_manager",
                    json!({
                        "code": "resume_plan_missing",
                        "text": format!("找不到计划 {plan_id}，本次运行不生成计划"),
                        "level": "warn",
                    }),
                );
                return None;
            }
            Err(error) => {
                tracing::warn!(%error, "读取计划失败");
                return None;
            }
        }
    }

    if !spec.enable_planning {
        return None;
    }
    let roles = spec.roles.clone()?;
    if !roles.has_role(AgentRole::Planner) {
        return None;
    }
    let goal = messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)
        .map(|message| message.content.clone())
        .unwrap_or_default();
    if goal.trim().is_empty() {
        return None;
    }

    // 给 planner 的会话背景：记忆摘要（若有）+ 最近几轮对话（截短），避免把整段历史塞给 planner
    let mut background = String::new();
    if let Some(system) = messages.first()
        && let Some(start) = system.content.find("## 记忆（")
    {
        let rest = &system.content[start..];
        let end = rest[3..]
            .find("\n## ")
            .map(|index| index + 3)
            .unwrap_or(rest.len());
        let block: String = rest[..end].chars().take(1200).collect();
        background.push_str(block.trim_end());
        background.push('\n');
    }
    if let Some(last_user) = messages
        .iter()
        .rposition(|message| message.role == Role::User)
    {
        let mut recent: Vec<&ChatMessage> = messages[..last_user]
            .iter()
            .filter(|message| message.role != Role::System)
            .collect();
        if recent.len() > 4 {
            recent = recent[recent.len() - 4..].to_vec();
        }
        if !recent.is_empty() {
            background.push_str("最近对话：\n");
            for message in recent {
                let label = match message.role {
                    Role::Assistant => "助手",
                    Role::User => "用户",
                    Role::Tool => "工具",
                    _ => "其他",
                };
                let text: String = message
                    .content
                    .replace('\n', " ")
                    .chars()
                    .take(400)
                    .collect();
                background.push_str(&format!("- {label}: {text}\n"));
            }
        }
    }
    let background = (!background.trim().is_empty()).then_some(background);

    // 给 planner 的工具上下文：已启用工具（仅名称，说明与 schema 以工具定义为准）与 CLI/MCP 工具的使用说明
    let mut tool_context = String::new();
    for (name, _, _) in spec.tools.spec_tuples() {
        tool_context.push_str(&format!("- {name}\n"));
    }
    let manifest_text = prompt::render_tool_manifest(&spec.tool_manifest);
    if !manifest_text.is_empty() {
        tool_context.push_str(&manifest_text);
        tool_context.push('\n');
    }
    if spec.board_tools {
        tool_context.push_str(
            "- task_board_list / task_board_create / task_board_update / board_finding_add：任务白板与关键情报共享工具\n",
        );
    }
    let tool_context = (!tool_context.trim().is_empty()).then_some(tool_context);

    match crate::planner::propose_plan_with_brief(
        &roles,
        &goal,
        spec.max_plan_nodes,
        tool_context.as_deref(),
        background.as_deref(),
    )
    .await
    {
        Ok((plan, stats)) => {
            record_call(spec, &stats, None).await;
            let plan_id = wc_core::ids::new_id("p");
            let save = SavePlan {
                id: plan_id.clone(),
                session_id: spec.session_id.clone(),
                run_id: spec.run_id.clone(),
                objective: plan.objective.clone(),
                revision: 0,
                status: "active".to_string(),
                analysis: plan.analysis.clone(),
                nodes: plan
                    .nodes
                    .iter()
                    .enumerate()
                    .map(|(index, node)| SavePlanNode {
                        node_key: node.node_key.clone(),
                        title: node.title.clone(),
                        kind: node.kind.as_str().to_string(),
                        status: NodeStatus::Pending.as_str().to_string(),
                        depends_on: node.depends_on.clone(),
                        tool_hint: node.tool_hint.clone(),
                        acceptance_json: node
                            .acceptance
                            .as_ref()
                            .and_then(|acceptance| serde_json::to_string(acceptance).ok()),
                        position: index as i64,
                    })
                    .collect(),
            };
            if let Err(error) = spec.store.save_plan(save).await {
                tracing::warn!(%error, "保存计划失败");
            }
            publish(
                spec,
                Channel::Plan,
                "revised",
                "plan_manager",
                json!({
                    "revision": 0,
                    "plan_id": plan_id,
                    "objective": plan.objective,
                    "analysis": plan.analysis,
                    "nodes": plan.nodes,
                }),
            );
            for node in &plan.nodes {
                publish(
                    spec,
                    Channel::Plan,
                    "task.created",
                    "plan_manager",
                    json!({
                        "task_id": node.node_key,
                        "title": node.title,
                        "kind": node.kind.as_str(),
                        "depends_on": node.depends_on,
                        "tool_hint": node.tool_hint,
                        "acceptance": node.acceptance,
                    }),
                );
            }
            // 计划节点同步到任务白板（任务下发 / 状态 / 验收跟踪）
            if spec.board_tools {
                for (index, node) in plan.nodes.iter().enumerate() {
                    let acceptance_json = node
                        .acceptance
                        .as_ref()
                        .and_then(|acceptance| serde_json::to_string(acceptance).ok());
                    let owner = match node.kind {
                        NodeKind::Work => "executor",
                        NodeKind::Check => "judge",
                    };
                    let _ = spec
                        .store
                        .board_sync_plan_task(
                            &spec.root_session_id,
                            Some(&spec.run_id),
                            &node.node_key,
                            &node.title,
                            node.tool_hint.as_deref(),
                            acceptance_json.as_deref(),
                            Some(owner),
                            index as i64,
                        )
                        .await;
                }
            }
            tracing::info!(
                session = %spec.session_id,
                run = %spec.run_id,
                nodes = plan.nodes.len(),
                "规划器已产出任务分解"
            );
            if let Some(system) = messages.first_mut() {
                system
                    .content
                    .push_str(&format!("\n\n[计划]\n{}", render_plan(&plan)));
            }
            Some(PlanRunState {
                plan,
                plan_id,
                revision: 0,
                statuses: HashMap::new(),
                attempts: HashMap::new(),
            })
        }
        Err(error) => {
            tracing::warn!(%error, "planner 生成计划失败，退回无计划运行");
            publish(
                spec,
                Channel::System,
                "notice",
                "plan_manager",
                json!({
                    "code": "planner_failed",
                    "text": truncate_text(&error.summary(), 200),
                    "level": "warn",
                }),
            );
            None
        }
    }
}

/// 计划概览文本（写进 system prompt）。
fn render_plan(plan: &crate::plan::Plan) -> String {
    let mut out = format!("目标：{}\n", plan.objective);
    if let Some(analysis) = &plan.analysis
        && !analysis.trim().is_empty()
    {
        out.push_str(&format!("分析：{}\n", analysis.trim()));
    }
    for node in &plan.nodes {
        out.push_str(&format!(
            "- {} [{}] {}（验收：{}）",
            node.node_key,
            node.kind.as_str(),
            node.title,
            node.acceptance
                .as_ref()
                .map(|acceptance| acceptance.summary())
                .unwrap_or_else(|| "无".to_string())
        ));
        if !node.depends_on.is_empty() {
            out.push_str(&format!("，依赖 {}", node.depends_on.join(",")));
        }
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// 单个节点的指令文本（发通道 + 注入上下文）。
fn render_instruction(node: &PlanNode) -> String {
    let mut out = format!("[当前任务 {}] {}", node.node_key, node.title);
    if let Some(hint) = &node.tool_hint
        && !hint.trim().is_empty()
    {
        out.push_str(&format!("\n建议工具：{hint}"));
    }
    if let Some(acceptance) = &node.acceptance {
        out.push_str(&format!("\n验收方式：{}", acceptance.summary()));
    }
    out.push_str("\n完成后不要再调用工具，直接用一段话说明你做了什么、结果如何。");
    out
}

/// 带计划的运行：按节点推进 + 验收 + 检查点。
async fn execute_plan(
    spec: RunSpec,
    mut messages: Vec<ChatMessage>,
    tool_specs: Vec<ToolSpec>,
    mut state: PlanRunState,
    started: Instant,
) -> RunOutcome {
    let mut total_usage = Usage::default();
    let mut turns = 0usize;
    let mut steps = 0usize;
    let max_steps = spec.budget.max_turns.max(1);
    let mut plan_wrap_up_sent = false;
    // subagents.auto：已派发给子代理但尚未轮到验收的节点（node_key -> subagent_id）
    let mut prefetched: HashMap<String, String> = HashMap::new();
    let mut prefetch_attempted: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    loop {
        if spec.cancel.is_cancelled() {
            return finalize(&spec, "cancelled", None, turns, total_usage, started).await;
        }
        if run_timeout_reached(&spec, started) {
            return finalize_run_timeout(&spec, turns, total_usage, started).await;
        }
        let spent = spec.prior_spent_tokens + total_usage.total();
        if spec.budget.tokens_exhausted(spent) {
            publish(
                &spec,
                Channel::System,
                "notice",
                "run_manager",
                json!({
                    "code": "budget_exhausted",
                    "text": format!("token 预算耗尽（已用 {spent} / 上限 {}）", spec.budget.max_tokens),
                    "level": "warn",
                }),
            );
            return finalize(
                &spec,
                "budget_exhausted",
                Some("预算耗尽".into()),
                turns,
                total_usage,
                started,
            )
            .await;
        }
        if !plan_wrap_up_sent && spec.budget.in_wrap_up(steps) {
            plan_wrap_up_sent = true;
            messages.push(ChatMessage::user(
                "预算即将耗尽：请停止探索，直接给出当前结论与未完成的事项。",
            ));
        }
        if steps >= max_steps {
            publish(
                &spec,
                Channel::System,
                "notice",
                "run_manager",
                json!({
                    "code": "budget_exhausted",
                    "text": format!("轮次预算耗尽（上限 {}）", spec.budget.max_turns),
                    "level": "warn",
                }),
            );
            return finalize(
                &spec,
                "budget_exhausted",
                Some(format!("达到最大轮次上限（{max_steps} 轮）")),
                turns,
                total_usage,
                started,
            )
            .await;
        }
        // 自动并发派发：把当前已就绪（依赖全完成）的 work 节点先交给子代理并行执行；
        // 轮到该节点时在下面 wait 子代理结果再走验收（不阻塞其他节点派发）。
        if spec.auto_subagents
            && let Some(handler) = spec.subagent_handler.clone()
        {
            let ready: Vec<PlanNode> = state
                .plan
                .nodes
                .iter()
                .filter(|candidate| {
                    candidate.kind == NodeKind::Work
                        && state.status_of(&candidate.node_key) == NodeStatus::Pending
                        && !prefetched.contains_key(&candidate.node_key)
                        && candidate
                            .depends_on
                            .iter()
                            .all(|dep| state.status_of(dep) == NodeStatus::Done)
                })
                .cloned()
                .collect();
            for ready_node in ready {
                let attempt = state
                    .attempts
                    .get(&ready_node.node_key)
                    .copied()
                    .unwrap_or(0);
                let attempt_key = format!("{}:{attempt}", ready_node.node_key);
                if !prefetch_attempted.insert(attempt_key) {
                    continue;
                }
                let request = crate::subagents::SubagentSpawnRequest {
                    node_key: Some(ready_node.node_key.clone()),
                    task_id: None,
                    title: ready_node.title.clone(),
                    instruction: render_instruction(&ready_node),
                    acceptance: ready_node
                        .acceptance
                        .as_ref()
                        .map(|acceptance| acceptance.summary()),
                    role: None,
                    max_turns: None,
                };
                match handler.spawn(request).await {
                    Ok(result) if !result.id.is_empty() => {
                        tracing::info!(
                            session = %spec.session_id,
                            run = %spec.run_id,
                            node = %ready_node.node_key,
                            subagent = %result.id,
                            "已派发子代理并发执行计划节点"
                        );
                        prefetched.insert(ready_node.node_key.clone(), result.id);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(
                            session = %spec.session_id,
                            node = %ready_node.node_key,
                            %error,
                            "自动派发子代理失败，节点将由父代理本地执行"
                        );
                    }
                }
            }
        }
        steps += 1;

        let Some(node) = state.current_node() else {
            if state.plan.all_done(&state.statuses) {
                let _ = spec
                    .store
                    .set_plan_status(&state.plan_id, "done", state.revision)
                    .await;
                publish(
                    &spec,
                    Channel::Eval,
                    "goal.outcome",
                    "evaluation_manager",
                    json!({
                        "outcome": "met",
                        "criteria_checked": state.plan.nodes.len(),
                        "loops": 0,
                    }),
                );
                return finalize(&spec, "completed", None, turns, total_usage, started).await;
            }
            let failed = state.plan.failed_nodes(&state.statuses);
            let _ = spec
                .store
                .set_plan_status(&state.plan_id, "failed", state.revision)
                .await;
            publish(
                &spec,
                Channel::Eval,
                "goal.outcome",
                "evaluation_manager",
                json!({
                    "outcome": "unmet",
                    "failed_nodes": failed,
                    "loops": 0,
                }),
            );
            return finalize(
                &spec,
                "failed",
                Some(format!("计划节点失败: {}", failed.join(","))),
                turns,
                total_usage,
                started,
            )
            .await;
        };

        // ---- 标记运行中 + 发布指令 ----
        let attempts_now = state.attempts.get(&node.node_key).copied().unwrap_or(0);
        let from_status = state.status_of(&node.node_key);
        state
            .statuses
            .insert(node.node_key.clone(), NodeStatus::Running);
        let _ = spec
            .store
            .set_node_status(
                &state.plan_id,
                &node.node_key,
                "running",
                None,
                Some(attempts_now),
            )
            .await;
        publish(
            &spec,
            Channel::Plan,
            "task.status",
            "plan_manager",
            json!({
                "task_id": node.node_key,
                "status": "running",
                "from": from_status.as_str(),
                "attempt": attempts_now,
            }),
        );
        if spec.board_tools {
            let _ = spec
                .store
                .board_set_task_status_by_node(
                    &spec.root_session_id,
                    &node.node_key,
                    "in_progress",
                    None,
                    None,
                )
                .await;
        }
        tracing::info!(
            session = %spec.session_id,
            run = %spec.run_id,
            node = %node.node_key,
            title = %node.title,
            "开始执行任务节点"
        );
        let instruction = render_instruction(&node);
        publish(
            &spec,
            Channel::Plan,
            "instruction.issued",
            "plan_manager",
            json!({
                "task_id": node.node_key,
                "revision": state.revision,
                "kind": node.kind.as_str(),
                "instruction": instruction,
            }),
        );
        messages.push(ChatMessage::user(instruction));

        // ---- work 节点：让 executor 干活直到它不再调用工具；check 节点直接验收 ----
        let mut node_error: Option<String> = None;
        let mut via_subagent = false;
        if node.kind == NodeKind::Work {
            if let Some(subagent_id) = prefetched.remove(&node.node_key) {
                via_subagent = true;
                if let Some(handler) = spec.subagent_handler.clone() {
                    match handler.wait(&subagent_id).await {
                        Ok(result) => {
                            let summary = result.result_summary.clone().unwrap_or_default();
                            let status = result.status.clone();
                            messages.push(ChatMessage::user(format!(
                                "[子代理执行结果] 节点 {} 已由子代理 {} 执行（status={}）。结果概要：{}",
                                node.node_key, subagent_id, status, summary
                            )));
                            if status != "done" {
                                node_error = Some(format!(
                                    "子代理 {} 执行未成功（{}）：{}",
                                    subagent_id,
                                    status,
                                    result.error.unwrap_or_default()
                                ));
                            }
                        }
                        Err(error) => {
                            node_error = Some(format!("等待子代理 {} 失败：{error}", subagent_id));
                        }
                    }
                } else {
                    node_error = Some("子代理回调不可用".to_string());
                }
            } else {
                match run_node_turns(
                    &spec,
                    &mut messages,
                    &tool_specs,
                    &mut turns,
                    &mut total_usage,
                    max_steps,
                )
                .await
                {
                    NodeTurnOutcome::Stopped => {}
                    NodeTurnOutcome::Cancelled => {
                        return finalize(&spec, "cancelled", None, turns, total_usage, started)
                            .await;
                    }
                    NodeTurnOutcome::Error(message) => {
                        return finalize(
                            &spec,
                            "failed",
                            Some(message),
                            turns,
                            total_usage,
                            started,
                        )
                        .await;
                    }
                    NodeTurnOutcome::Limit => {
                        node_error = Some("节点消耗了过多轮次".to_string());
                    }
                }
            }
        }
        // 关键情报共享：执行器结果概要 / 执行错误（子代理结果由子代理完成回调写入白板）
        if node.kind == NodeKind::Work && spec.board_tools {
            if let Some(reason) = &node_error {
                board_finding(
                    &spec,
                    "execution_error",
                    Some(&node.node_key),
                    format!(
                        "节点 {}「{}」执行出错：{}",
                        node.node_key, node.title, reason
                    ),
                    if via_subagent { "subagent" } else { "executor" },
                )
                .await;
            } else if !via_subagent {
                let summary = messages
                    .iter()
                    .rev()
                    .filter(|message| {
                        message.role == Role::Assistant && !message.content.trim().is_empty()
                    })
                    .map(|message| truncate_text(message.content.trim(), 600))
                    .next()
                    .unwrap_or_default();
                if !summary.is_empty() {
                    board_finding(
                        &spec,
                        "result_summary",
                        Some(&node.node_key),
                        format!(
                            "节点 {}「{}」执行结果概要：{}",
                            node.node_key, node.title, summary
                        ),
                        "executor",
                    )
                    .await;
                }
            }
        }
        if spec.cancel.is_cancelled() {
            return finalize(&spec, "cancelled", None, turns, total_usage, started).await;
        }

        // ---- 验收评估 ----
        let verdict_value = if let Some(reason) = &node_error {
            json!({
                "criterion_id": node.node_key,
                "passed": false,
                "verified": false,
                "source": "deterministic",
                "evidence_refs": [],
                "reason": reason,
            })
        } else if let Some(acceptance) = &node.acceptance {
            let existing = spec
                .store
                .evidence_for_run(&spec.run_id)
                .await
                .unwrap_or_default();
            let mut ctx = EvalContext::new(
                &node.node_key,
                spec.tools.clone(),
                ToolContext::new(&spec.workdir)
                    .with_timeout(spec.tool_timeout)
                    .with_cancel(spec.cancel.clone()),
            )
            .with_evidence(existing.clone());
            if spec.judge_send_evidence_body && !existing.is_empty() {
                // 按 `judge.send_evidence_body` 把证据正文交给 judge（读不到就跳过）。
                let mut bodies = Vec::new();
                for evidence_id in &existing {
                    if let Ok(Some(text)) = spec.store.evidence_content(evidence_id).await {
                        bodies.push((evidence_id.clone(), text));
                    }
                }
                ctx = ctx.with_evidence_bodies(bodies);
            }
            if let Some(roles) = spec.roles.clone() {
                ctx = ctx.with_runtime(roles);
            }
            let outcome = evaluate_acceptance(acceptance, &ctx).await;
            if let Some(stats) = &outcome.stats {
                record_call(&spec, stats, None).await;
            }
            let mut verdict = outcome.verdict.clone();
            if let Some(evidence) = outcome.evidence {
                match spec
                    .store
                    .save_evidence(SaveEvidence {
                        session_id: spec.session_id.clone(),
                        run_id: Some(spec.run_id.clone()),
                        tool_call_id: None,
                        kind: evidence.kind.clone(),
                        bytes: evidence.bytes.clone(),
                        mime: evidence.mime.clone(),
                        meta_json: Some(evidence.meta.to_string()),
                    })
                    .await
                {
                    Ok(saved) => verdict.evidence_refs.push(saved.id),
                    Err(error) => tracing::warn!(%error, "证据落盘失败"),
                }
            }
            let _ = spec
                .store
                .record_evaluation(SaveEvaluation {
                    session_id: spec.session_id.clone(),
                    run_id: Some(spec.run_id.clone()),
                    task_id: Some(node.node_key.clone()),
                    criterion_id: Some(verdict.criterion_id.clone()),
                    passed: verdict.passed,
                    evidence_refs: verdict.evidence_refs.clone(),
                    reason: verdict.reason.clone(),
                    source: verdict.source.as_str().to_string(),
                })
                .await;
            publish(
                &spec,
                Channel::Eval,
                "evaluation.result",
                "evaluation_manager",
                json!({
                    "criterion_id": verdict.criterion_id,
                    "task_id": node.node_key,
                    "passed": verdict.passed,
                    "verified": verdict.verified,
                    "source": verdict.source.as_str(),
                    "evidence_refs": verdict.evidence_refs,
                    "reason": verdict.reason,
                }),
            );
            serde_json::to_value(&verdict).unwrap_or_else(|_| json!({}))
        } else {
            json!({
                "criterion_id": node.node_key,
                "passed": true,
                "verified": true,
                "source": "deterministic",
                "evidence_refs": [],
                "reason": "work 节点无验收定义，按模型结束本轮完成",
            })
        };

        let node_passed = verdict_value["passed"].as_bool().unwrap_or(false)
            && verdict_value["verified"].as_bool().unwrap_or(false);
        let verdict_text = verdict_value.to_string();

        // 关键情报共享：验证器验收结果 / 存在问题 / 产物文档摘要与路径
        if spec.board_tools {
            let source = verdict_value["source"].as_str().unwrap_or("deterministic");
            let reason = verdict_value["reason"].as_str().unwrap_or("");
            let criterion = node
                .acceptance
                .as_ref()
                .map(|acceptance| acceptance.summary())
                .unwrap_or_else(|| "无验收定义".to_string());
            let actor = if source == "judge" {
                "judge"
            } else {
                "verifier"
            };
            board_finding(
                &spec,
                "verification",
                Some(&node.node_key),
                format!(
                    "节点 {}「{}」验收{}（{}）：{}；验收标准：{}",
                    node.node_key,
                    node.title,
                    if node_passed { "通过" } else { "未通过" },
                    source,
                    reason,
                    criterion
                ),
                actor,
            )
            .await;
            if !node_passed {
                board_finding(
                    &spec,
                    "problem",
                    Some(&node.node_key),
                    format!(
                        "节点 {}「{}」验收存在问题：{}",
                        node.node_key, node.title, reason
                    ),
                    actor,
                )
                .await;
            }
            if node_passed && let Some(Acceptance::Artifact { path, .. }) = &node.acceptance {
                let full_path = spec.workdir.join(path);
                let (len, excerpt) = match tokio::fs::read(&full_path).await {
                    Ok(bytes) => {
                        let len = bytes.len();
                        let head = &bytes[..bytes.len().min(400)];
                        let text = String::from_utf8_lossy(head);
                        let excerpt: String =
                            text.replace('\n', " ").trim().chars().take(180).collect();
                        (len, excerpt)
                    }
                    Err(_) => (0, String::new()),
                };
                board_finding(
                    &spec,
                    "document",
                    Some(&node.node_key),
                    format!("产物文档 {}（{} 字节）：摘要：{}", path, len, excerpt),
                    "verifier",
                )
                .await;
            }
        }

        // ---- Plan / Evaluation 两个管理器也各自过一次压缩判定（阈值同源） ----
        if let Some(roles) = spec.roles.clone() {
            let plan_text = format!(
                "目标：{}\n{}",
                state.plan.objective,
                render_plan(&state.plan)
            );
            compact_aux_view(&spec, &roles, ManagerKind::Plan, &plan_text, turns).await;
            let eval_text = format!(
                "验收项：{}；判定：{}；证据：{}",
                node.node_key,
                verdict_value["reason"].as_str().unwrap_or(""),
                verdict_value["evidence_refs"]
                    .as_array()
                    .map(|refs| refs
                        .iter()
                        .filter_map(|value| value.as_str())
                        .collect::<Vec<_>>()
                        .join(", "))
                    .unwrap_or_default()
            );
            compact_aux_view(&spec, &roles, ManagerKind::Evaluation, &eval_text, turns).await;
        }

        if node_passed {
            state
                .statuses
                .insert(node.node_key.clone(), NodeStatus::Done);
            let _ = spec
                .store
                .set_node_status(
                    &state.plan_id,
                    &node.node_key,
                    "done",
                    Some(&verdict_text),
                    Some(attempts_now),
                )
                .await;
            publish(
                &spec,
                Channel::Plan,
                "task.status",
                "plan_manager",
                json!({
                    "task_id": node.node_key,
                    "status": "done",
                    "verdict": verdict_value,
                }),
            );
            if spec.board_tools {
                let summary = messages
                    .iter()
                    .rev()
                    .filter(|message| {
                        message.role == Role::Assistant && !message.content.trim().is_empty()
                    })
                    .map(|message| truncate_text(message.content.trim(), 400))
                    .next();
                let note = format!(
                    "验收通过（{}）：{}",
                    verdict_value["source"].as_str().unwrap_or("deterministic"),
                    verdict_value["reason"].as_str().unwrap_or("")
                );
                let _ = spec
                    .store
                    .board_set_task_status_by_node(
                        &spec.root_session_id,
                        &node.node_key,
                        "done",
                        summary.as_deref(),
                        Some(&note),
                    )
                    .await;
                tracing::info!(session = %spec.session_id, node = %node.node_key, "计划节点验收通过");
            }
            let _ = spec
                .store
                .save_checkpoint(&spec.run_id, &state.checkpoint_json(turns))
                .await;
        } else {
            let next_attempt = attempts_now + 1;
            state.attempts.insert(node.node_key.clone(), next_attempt);
            if next_attempt < MAX_NODE_ATTEMPTS && node.kind != NodeKind::Check {
                publish(
                    &spec,
                    Channel::Eval,
                    "feedback",
                    "evaluation_manager",
                    json!({
                        "target": "plan",
                        "ref_task_id": node.node_key,
                        "text": format!(
                            "节点 {} 未通过验收：{}（第 {next_attempt} 次尝试）——请修正后重试",
                            node.node_key,
                            verdict_value["reason"].as_str().unwrap_or("未知原因")
                        ),
                    }),
                );
                state
                    .statuses
                    .insert(node.node_key.clone(), NodeStatus::Pending);
                let _ = spec
                    .store
                    .set_node_status(
                        &state.plan_id,
                        &node.node_key,
                        "pending",
                        Some(&verdict_text),
                        Some(next_attempt),
                    )
                    .await;
                publish(
                    &spec,
                    Channel::Plan,
                    "task.status",
                    "plan_manager",
                    json!({
                        "task_id": node.node_key,
                        "status": "pending",
                        "from": "running",
                        "reason": "evaluation_failed",
                        "attempt": next_attempt,
                    }),
                );
                messages.push(ChatMessage::user(format!(
                    "节点 {} 的验收没有通过：{}。请修正后重新完成该节点。",
                    node.node_key,
                    verdict_value["reason"].as_str().unwrap_or("未知原因")
                )));
                if spec.board_tools {
                    let note = format!(
                        "验收未通过（第 {next_attempt} 次重试）：{}",
                        verdict_value["reason"].as_str().unwrap_or("未知原因")
                    );
                    let _ = spec
                        .store
                        .board_set_task_status_by_node(
                            &spec.root_session_id,
                            &node.node_key,
                            "in_progress",
                            None,
                            Some(&note),
                        )
                        .await;
                }
            } else {
                state
                    .statuses
                    .insert(node.node_key.clone(), NodeStatus::Failed);
                let reason = verdict_value["reason"].as_str().unwrap_or("未知原因");
                tracing::warn!(
                    session = %spec.session_id,
                    node = %node.node_key,
                    reason = %reason,
                    attempt = next_attempt,
                    "计划节点验收失败"
                );
                let _ = spec
                    .store
                    .set_node_status(
                        &state.plan_id,
                        &node.node_key,
                        "failed",
                        Some(&verdict_text),
                        Some(next_attempt),
                    )
                    .await;
                publish(
                    &spec,
                    Channel::Eval,
                    "feedback",
                    "evaluation_manager",
                    json!({
                        "target": "plan",
                        "ref_task_id": node.node_key,
                        "text": format!(
                            "节点 {} 验收未通过（已终止）：{}",
                            node.node_key, reason
                        ),
                    }),
                );
                publish(
                    &spec,
                    Channel::Plan,
                    "task.status",
                    "plan_manager",
                    json!({
                        "task_id": node.node_key,
                        "status": "failed",
                        "verdict": verdict_value,
                    }),
                );
                if spec.board_tools {
                    let note = format!(
                        "验收失败：{}",
                        verdict_value["reason"].as_str().unwrap_or("未知原因")
                    );
                    let _ = spec
                        .store
                        .board_set_task_status_by_node(
                            &spec.root_session_id,
                            &node.node_key,
                            "failed",
                            None,
                            Some(&note),
                        )
                        .await;
                }
                let _ = spec
                    .store
                    .save_checkpoint(&spec.run_id, &state.checkpoint_json(turns))
                    .await;
            }
        }
    }
}

/// 一个工作节点内的模型/工具轮次，直到模型不再调用工具。
enum NodeTurnOutcome {
    Stopped,
    Cancelled,
    Error(String),
    Limit,
}

async fn run_node_turns(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    tool_specs: &[ToolSpec],
    turns: &mut usize,
    total_usage: &mut Usage,
    max_turns: usize,
) -> NodeTurnOutcome {
    loop {
        if *turns >= max_turns {
            return NodeTurnOutcome::Limit;
        }
        if spec.cancel.is_cancelled() {
            return NodeTurnOutcome::Cancelled;
        }
        let turn = *turns;
        *turns += 1;

        // 上下文压缩（与普通路径同一套配置/阈值；没超阈值时 maybe_compact 自己返回 skipped）
        if let Some(roles) = spec.roles.clone() {
            let system_text = messages
                .first()
                .map(|message| message.content.clone())
                .unwrap_or_default();
            compact_now(
                spec,
                &roles,
                tool_specs,
                messages,
                &system_text,
                false,
                turn,
            )
            .await;
        }

        let mut overflow_retried = false;
        let mut stream = loop {
            let request = ChatRequest {
                model: String::new(),
                messages: crate::context::fold_old_tool_results(
                    messages,
                    spec.keep_recent_tool_results,
                    spec.fold_tool_result_min_chars,
                ),
                tools: tool_specs.to_vec(),
                temperature: None,
                max_output: None,
                thinking: None,
            };
            match spec.provider.stream(request).await {
                Ok(stream) => break stream,
                Err(error) => {
                    if error.code() == ErrorCode::ContextOverflow
                        && !overflow_retried
                        && let Some(roles) = spec.roles.clone()
                    {
                        overflow_retried = true;
                        let system_text = messages
                            .first()
                            .map(|message| message.content.clone())
                            .unwrap_or_default();
                        compact_now(spec, &roles, tool_specs, messages, &system_text, true, turn)
                            .await;
                        continue;
                    }
                    publish_error(spec, &error, "provider");
                    return NodeTurnOutcome::Error(error.summary());
                }
            }
        };

        let mut text = String::new();
        let mut accumulator = ToolCallAccumulator::new();
        let mut turn_usage = Usage::default();
        let mut stream_error: Option<wc_llm::LlmError> = None;

        loop {
            let next = tokio::select! {
                _ = spec.cancel.cancelled() => {
                    drop(stream);
                    return NodeTurnOutcome::Cancelled;
                }
                next = stream.next() => next,
            };
            match next {
                None => break,
                Some(Err(error)) => {
                    stream_error = Some(error);
                    break;
                }
                Some(Ok(event)) => match event {
                    AssistantEvent::TextDelta(delta) => {
                        text.push_str(&delta);
                        spec.deltas.publish(DeltaEvent::new(
                            &spec.session_id,
                            &spec.run_id,
                            turn,
                            DeltaKind::Text,
                            delta,
                        ));
                    }
                    AssistantEvent::ThinkingDelta(delta) => {
                        spec.deltas.publish(DeltaEvent::new(
                            &spec.session_id,
                            &spec.run_id,
                            turn,
                            DeltaKind::Thinking,
                            delta,
                        ));
                    }
                    AssistantEvent::ToolCallDelta {
                        index,
                        id,
                        name,
                        arguments_delta,
                    } => accumulator.apply(index, id.as_deref(), name.as_deref(), &arguments_delta),
                    AssistantEvent::Usage(usage) => turn_usage = usage,
                    AssistantEvent::Finish { .. } => {}
                },
            }
        }

        if let Some(error) = stream_error {
            if !text.is_empty() {
                let content = MessageContent::text(&text);
                let _ = spec
                    .store
                    .append_message(
                        &spec.session_id,
                        Some(&spec.run_id),
                        "assistant",
                        &content.to_json(),
                        Some(spec.provider.model()),
                        Some(spec.provider.model()),
                        Some("executor"),
                    )
                    .await;
            }
            publish_error(spec, &error, "provider_stream");
            return NodeTurnOutcome::Error(error.summary());
        }

        total_usage.input += turn_usage.input;
        total_usage.output += turn_usage.output;
        total_usage.cache_read += turn_usage.cache_read;

        let tool_calls = accumulator.finish();
        let content = MessageContent::with_tools(&text, tool_calls.clone());
        if (!text.is_empty() || !tool_calls.is_empty())
            && let Err(error) = spec
                .store
                .append_message(
                    &spec.session_id,
                    Some(&spec.run_id),
                    "assistant",
                    &content.to_json(),
                    Some(spec.provider.model()),
                    Some(spec.provider.model()),
                    Some("executor"),
                )
                .await
        {
            tracing::warn!(%error, "助手消息落库失败");
        }
        let _ = spec
            .store
            .add_run_usage(&spec.run_id, turn_usage.total() as i64, 1)
            .await;

        let (executor_profile, executor_is_local) = spec
            .roles
            .as_ref()
            .and_then(|roles| roles.executor_profile())
            .map(|profile| (profile.name.clone(), profile.is_local()))
            .unwrap_or_else(|| (spec.provider.model().to_string(), false));
        record_call(
            spec,
            &CallStats {
                role: AgentRole::Executor,
                profile: executor_profile,
                model: spec.provider.model().to_string(),
                is_local: executor_is_local,
                usage: turn_usage,
                fallbacks: Vec::new(),
            },
            Some(turn),
        )
        .await;

        messages.push(ChatMessage {
            role: Role::Assistant,
            content: text,
            tool_calls: tool_calls.clone(),
            tool_call_id: None,
            tool_name: None,
        });

        if tool_calls.is_empty() {
            return NodeTurnOutcome::Stopped;
        }
        for call in &tool_calls {
            if spec.cancel.is_cancelled() {
                return NodeTurnOutcome::Cancelled;
            }
            run_tool(spec, messages, call).await;
        }
    }
}

#[cfg(test)]
mod event_kind_tests {
    use super::*;

    #[test]
    fn compaction_events_use_registered_channel_kinds() {
        for status in [CompactionStatus::Done, CompactionStatus::Skipped] {
            let kind = compaction_event_kind(status);
            assert!(
                wc_core::channel::is_known_kind(Channel::Context, kind),
                "context 通道消息 kind 必须与 KNOWN_KINDS / 文档 / 前端渲染表一致: {kind}"
            );
        }
    }
}
