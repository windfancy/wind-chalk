//! 设置项注册表（§6.3）：单一事实源里的「有哪些键、默认值、类型、范围」。
//!
//! 面板、`/api/settings`、文档都从这里派生，避免三处漂移（沿用 wind-pi 的
//! `SettingKey::ALL` + 分组边界的思路，但这里只需要一张表）。
//! 新增设置项时要同时改：本表 + `docs/development-plan.md` 附录 A.1。

use serde_json::{Value, json};

use crate::profile::FieldProblem;

/// 设置项的取值类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKind {
    Int,
    Bool,
    /// 枚举字符串：合法取值写在 [`SettingSpec::values`]。
    Enum,
    Str,
}

/// 一个设置项的规格。
#[derive(Debug, Clone, Copy)]
pub struct SettingSpec {
    pub key: &'static str,
    pub kind: SettingKind,
    /// 默认值（JSON）。`Enum`/`Str` 是字符串，`Int` 是整数，`Bool` 是布尔。
    pub default: fn() -> Value,
    pub min: Option<i64>,
    pub max: Option<i64>,
    /// `Enum` 的合法取值。
    pub values: &'static [&'static str],
    pub description: &'static str,
}

/// 全部已登记的设置项（顺序即 UI 顺序）。
pub const SETTINGS: &[SettingSpec] = &[
    SettingSpec {
        key: "context.compaction.percent",
        kind: SettingKind::Int,
        default: || json!(80),
        min: Some(1),
        max: Some(95),
        values: &[],
        description: "上下文压缩阈值百分比（三个管理器共用；1–95，沿用 wind-pi 的 MIN=1/MAX=95）",
    },
    SettingSpec {
        key: "context.compaction.keep_recent_tokens",
        kind: SettingKind::Int,
        default: || json!(6_000),
        min: Some(0),
        max: Some(1_000_000),
        values: &[],
        description: "压缩时保留的最近尾部 token 数（会按 effective_keep 钳制到阈值一半以内）",
    },
    SettingSpec {
        key: "context.compaction.hard_trim_percent",
        kind: SettingKind::Int,
        default: || json!(95),
        min: Some(1),
        max: Some(100),
        values: &[],
        description: "超过该百分比直接硬裁剪，不再等摘要",
    },
    SettingSpec {
        key: "context.compaction.chunk_tokens",
        kind: SettingKind::Int,
        default: || json!(24_576),
        min: Some(512),
        max: Some(200_000),
        values: &[],
        description: "分块 map-reduce 压缩的块上限（取 min(compactor 窗口×percent, 该值)）",
    },
    SettingSpec {
        key: "context.keep_recent_tool_results",
        kind: SettingKind::Int,
        default: || json!(2),
        min: Some(0),
        max: Some(50),
        values: &[],
        description: "上下文压缩发生时保留最近几条工具输出的原文，其余大输出折叠为占位符（日常轮次不逐轮折叠，保证前缀缓存命中；原始记录与证据完整保留）",
    },
    SettingSpec {
        key: "context.fold_tool_result_min_chars",
        kind: SettingKind::Int,
        default: || json!(200),
        min: Some(0),
        max: Some(100_000),
        values: &[],
        description: "上下文压缩时旧工具输出超过多少字符才折叠（太小/太短的输出保留原样；日常轮次不改写历史）",
    },
    SettingSpec {
        key: "limits.max_turns",
        kind: SettingKind::Int,
        default: || json!(40),
        min: Some(1),
        max: Some(500),
        values: &[],
        description: "单次运行的最大模型轮次",
    },
    SettingSpec {
        key: "limits.budget_tokens",
        kind: SettingKind::Int,
        default: || json!(0),
        min: Some(0),
        max: Some(100_000_000),
        values: &[],
        description: "单次运行的 token 上限（0 = 不限）",
    },
    SettingSpec {
        key: "limits.tool_timeout_seconds",
        kind: SettingKind::Int,
        default: || json!(120),
        min: Some(1),
        max: Some(3600),
        values: &[],
        description: "单次工具调用的墙钟上限",
    },
    SettingSpec {
        key: "context.history_messages",
        kind: SettingKind::Int,
        default: || json!(60),
        min: Some(20),
        max: Some(200),
        values: &[],
        description: "每次运行从数据库加载的历史消息条数上限（20–200，按完整工具轮组对齐）",
    },
    SettingSpec {
        key: "review.evidence_body_chars",
        kind: SettingKind::Int,
        default: || json!(4000),
        min: Some(200),
        max: Some(100_000),
        values: &[],
        description: "approver 自动审核 finding 时单条证据正文的字符预算（超长取头 40% + 中 20% + 尾 40%）",
    },
    SettingSpec {
        key: "limits.run_timeout_minutes",
        kind: SettingKind::Int,
        default: || json!(60),
        min: Some(1),
        max: Some(1440),
        values: &[],
        description: "单次运行的墙钟上限",
    },
    SettingSpec {
        key: "tools.allow_risk",
        kind: SettingKind::Enum,
        default: || json!("medium"),
        min: None,
        max: None,
        values: &["none", "low", "medium", "high", "critical"],
        description: "工具风险上限（高于此档的调用需经审批门批准；人工/模型/Turbo 审批通过后不再受该上限拦截；也可改用 tools.policies 逐工具覆盖风险档）",
    },
    SettingSpec {
        key: "tools.turbo",
        kind: SettingKind::Bool,
        default: || json!(false),
        min: None,
        max: None,
        values: &[],
        description: "Turbo 模式：风险上限/审批规则触发的审批自动放行（decided_by=turbo；硬拒规则、强制审批策略与目标范围仍生效）",
    },
    SettingSpec {
        key: "approvals.model_auto_enabled",
        kind: SettingKind::Bool,
        default: || json!(true),
        min: None,
        max: None,
        values: &[],
        description: "启用 approver 角色模型自动审批（默认开启；需在角色编排显式绑定 approver 模型；硬拒规则、目标范围外、强制审批策略与超过风险上限的工具仍强制人工；关闭则全部人工）",
    },
    SettingSpec {
        key: "approvals.model_auto_max_risk",
        kind: SettingKind::Enum,
        default: || json!("high"),
        min: None,
        max: None,
        values: &["none", "low", "medium", "high", "critical"],
        description: "允许模型自动批准的最高工具风险档（默认 high；none=工具调用全人工；高于该档强制人工）",
    },
    SettingSpec {
        key: "approvals.model_auto_evidence",
        kind: SettingKind::Bool,
        default: || json!(true),
        min: None,
        max: None,
        values: &[],
        description: "启用 approver 角色对证据真实性/一致性的核验建议（模型仅给建议，不自动改验证状态）",
    },
    SettingSpec {
        key: "approvals.model_auto_finding",
        kind: SettingKind::Bool,
        default: || json!(true),
        min: None,
        max: None,
        values: &[],
        description: "启用 approver 角色对 finding 的自动审核：finding 创建后后台自动触发，仅关联本 run/本节点真实产出的证据；结论为 supports 且给出有效证据引用时才自动标 verified（verified_by=approver），contradicts/insufficient 只写中文审核备注待人工复核",
    },
    SettingSpec {
        key: "approvals.model_auto_timeout_seconds",
        kind: SettingKind::Int,
        default: || json!(30),
        min: Some(5),
        max: Some(300),
        values: &[],
        description: "模型自动审批的超时（秒）；超时或模型不可用时回落人工审批",
    },
    SettingSpec {
        key: "tools.target_scope",
        kind: SettingKind::Str,
        default: || json!("[]"),
        min: None,
        max: None,
        values: &[],
        description: "目标范围限制（JSON 字符串数组，支持域名、*.example.com、IPv4 CIDR、URL、端口、路径前缀与 HTTP 方法；空=不限制；只对能识别出 URL/host 的参数生效）",
    },
    SettingSpec {
        key: "tools.target_scope_mode",
        kind: SettingKind::Enum,
        default: || json!("approval"),
        min: None,
        max: None,
        values: &["approval", "deny"],
        description: "命中目标范围外时：approval = 挂起等人工审批，deny = 直接拒绝",
    },
    SettingSpec {
        key: "tools.rate_limit_per_minute",
        kind: SettingKind::Int,
        default: || json!(0),
        min: Some(0),
        max: Some(60_000),
        values: &[],
        description: "工具调用速率上限（次/分钟；0 = 不限；基于令牌桶，超限异步等待）",
    },
    SettingSpec {
        key: "tools.network_timeout_seconds",
        kind: SettingKind::Int,
        default: || json!(15),
        min: Some(1),
        max: Some(120),
        values: &[],
        description: "内置网络工具单次请求超时（秒）",
    },
    SettingSpec {
        key: "tools.max_response_bytes",
        kind: SettingKind::Int,
        default: || json!(1_048_576),
        min: Some(1024),
        max: Some(8_388_608),
        values: &[],
        description: "内置 HTTP 工具单次响应体字节上限",
    },
    SettingSpec {
        key: "tools.evidence_max_chars",
        kind: SettingKind::Int,
        default: || json!(8_000),
        min: Some(500),
        max: Some(200_000),
        values: &[],
        description: "evidence_get 默认返回的最大字符数（可用 limit 分段读取）",
    },
    SettingSpec {
        key: "tools.network_proxy",
        kind: SettingKind::Str,
        default: || json!(""),
        min: None,
        max: None,
        values: &[],
        description: "内置网络工具出站代理（http://host:port；空 = 直连）",
    },
    SettingSpec {
        key: "tools.osint_sources",
        kind: SettingKind::Str,
        default: || {
            json!(
                r#"{"ct":"https://crt.sh/?q=%25.{domain}&output=json","rdap":"https://rdap.org/{kind}/{target}","dns_resolver":"1.1.1.1:53"}"#
            )
        },
        min: None,
        max: None,
        values: &[],
        description: "被动情报数据源模板（JSON 对象：ct / rdap / dns_resolver；{domain}/{kind}/{target} 为占位符）",
    },
    SettingSpec {
        key: "limits.question_timeout_seconds",
        kind: SettingKind::Int,
        default: || json!(1800),
        min: Some(5),
        max: Some(86_400),
        values: &[],
        description: "ask_question 超时（秒）；超时按「用户未回答」返回模型",
    },
    SettingSpec {
        key: "prompts.skills_enabled",
        kind: SettingKind::Bool,
        default: || json!(true),
        min: None,
        max: None,
        values: &[],
        description: "是否加载 skills（全局 + 已信任的项目级；等价于 --no-skills 关闭）",
    },
    SettingSpec {
        key: "prompts.templates_enabled",
        kind: SettingKind::Bool,
        default: || json!(true),
        min: None,
        max: None,
        values: &[],
        description: "是否加载 prompt-templates（全局 + 已信任的项目级）",
    },
    SettingSpec {
        key: "prompts.recall_max_chars",
        kind: SettingKind::Int,
        default: || json!(1_200),
        min: Some(500),
        max: Some(100_000),
        values: &[],
        description: "skills / prompt-templates 目录注入 system prompt 的总字符预算（技能正文由 skill 工具按需取回）",
    },
    SettingSpec {
        key: "subagents.enabled",
        kind: SettingKind::Bool,
        default: || json!(true),
        min: None,
        max: None,
        values: &[],
        description: "启用子代理模式（父代理可派生独立子会话执行任务，共享任务白板与数据共享（只读看板））",
    },
    SettingSpec {
        key: "subagents.auto",
        kind: SettingKind::Bool,
        default: || json!(true),
        min: None,
        max: None,
        values: &[],
        description: "计划节点自动并发派发给子代理：work 节点依赖满足时自动 spawn 子代理执行（受并发/深度上限约束）",
    },
    SettingSpec {
        key: "subagents.max_concurrent",
        kind: SettingKind::Int,
        default: || json!(3),
        min: Some(1),
        max: Some(16),
        values: &[],
        description: "单个根会话同时运行的子代理数量上限（超出排队 queued）",
    },
    SettingSpec {
        key: "subagents.max_per_session",
        kind: SettingKind::Int,
        default: || json!(8),
        min: Some(1),
        max: Some(64),
        values: &[],
        description: "单个根会话累计可创建的子代理数量上限（含已结束）",
    },
    SettingSpec {
        key: "subagents.max_depth",
        kind: SettingKind::Int,
        default: || json!(1),
        min: Some(0),
        max: Some(3),
        values: &[],
        description: "子代理最大嵌套深度（1 = 父代理可派生子代理、子代理不可再派生）",
    },
    SettingSpec {
        key: "subagents.timeout_seconds",
        kind: SettingKind::Int,
        default: || json!(600),
        min: Some(30),
        max: Some(7200),
        values: &[],
        description: "单个子代理运行墙钟超时（秒）",
    },
    SettingSpec {
        key: "subagents.max_turns",
        kind: SettingKind::Int,
        default: || json!(20),
        min: Some(1),
        max: Some(200),
        values: &[],
        description: "单个子代理最大轮次上限（覆盖 limits.max_turns）",
    },
    SettingSpec {
        key: "notify.enabled",
        kind: SettingKind::Bool,
        default: || json!(true),
        min: None,
        max: None,
        values: &[],
        description: "启用通知渠道（运行结束/失败、子代理结束、待审批、待回答时推送；需在「通知」页添加渠道）",
    },
    SettingSpec {
        key: "notify.timeout_seconds",
        kind: SettingKind::Int,
        default: || json!(5),
        min: Some(1),
        max: Some(60),
        values: &[],
        description: "单次通知请求超时（秒）",
    },
    SettingSpec {
        key: "notify.allow_private_urls",
        kind: SettingKind::Bool,
        default: || json!(false),
        min: None,
        max: None,
        values: &[],
        description: "允许通知 Webhook 指向私网/环回/链路本地地址（默认禁止，防 SSRF；内网自建接收端可显式开启）",
    },
    SettingSpec {
        key: "llm.records.enabled",
        kind: SettingKind::Bool,
        default: || json!(true),
        min: None,
        max: None,
        values: &[],
        description: "记录每次模型请求/响应（已脱敏，可在「模型记录」页查看审计）",
    },
    SettingSpec {
        key: "llm.records.max_rows",
        kind: SettingKind::Int,
        default: || json!(500),
        min: Some(10),
        max: Some(100_000),
        values: &[],
        description: "LLM 请求记录最多保留条数（超过后自动删最旧的）",
    },
    SettingSpec {
        key: "llm.records.max_chars",
        kind: SettingKind::Int,
        default: || json!(200_000),
        min: Some(1_000),
        max: Some(5_000_000),
        values: &[],
        description: "单条 LLM 记录里 request/response 文本的最大保留字符数（超出截断）",
    },
    SettingSpec {
        key: "workspace.default_cwd",
        kind: SettingKind::Str,
        default: || json!(""),
        min: None,
        max: None,
        values: &[],
        description: "新建会话未指定 cwd 时的默认工作空间目录（绝对路径；空 = 用服务进程当前目录）",
    },
    SettingSpec {
        key: "memory.enabled",
        kind: SettingKind::Bool,
        default: || json!(true),
        min: None,
        max: None,
        values: &[],
        description: "是否启用记忆 L1–L3（memory_search 按需召回 + 成功结束后用 memory 角色抽取）",
    },
    SettingSpec {
        key: "memory.digest_input_chars",
        kind: SettingKind::Int,
        default: || json!(24_000),
        min: Some(1_000),
        max: Some(500_000),
        values: &[],
        description: "工具输出做 digest 时送入 digest 模型的最大输入字符数（超出先截断）",
    },
    SettingSpec {
        key: "memory.recall_max_tokens",
        kind: SettingKind::Int,
        default: || json!(400),
        min: Some(0),
        max: Some(100_000),
        values: &[],
        description: "memory_search 单次召回的 token 预算（0 = 不召回；还会被压缩阈值 / 4 封顶）",
    },
    SettingSpec {
        key: "memory.auto_extract",
        kind: SettingKind::Bool,
        default: || json!(true),
        min: None,
        max: None,
        values: &[],
        description: "成功结束后自动抽取经验记忆（只从结构化事实/结论抽取，L3 仅存经验/约定/习惯；资产事实归探索图）",
    },
    SettingSpec {
        key: "memory.scope_isolated_recall",
        kind: SettingKind::Bool,
        default: || json!(true),
        min: None,
        max: None,
        values: &[],
        description: "经验召回按会话授权范围（资产组）隔离，防止多目标授权测试间串用情报（空 scope_key 的通用经验仍可见）",
    },
    SettingSpec {
        key: "memory.planner_experience_tokens",
        kind: SettingKind::Int,
        default: || json!(300),
        min: Some(0),
        max: Some(4_000),
        values: &[],
        description: "规划阶段注入带资产/证据/授权范围锚点的经验记忆 token 预算（0 = 不注入）",
    },
    SettingSpec {
        key: "memory.rejected_ttl_days",
        kind: SettingKind::Int,
        default: || json!(30),
        min: Some(0),
        max: Some(365),
        values: &[],
        description: "拒绝过的记忆候选在多少天内不得被重新抽取为候选（0 = 不记住拒绝）",
    },
    SettingSpec {
        key: "memory.recall_half_life_days",
        kind: SettingKind::Int,
        default: || json!(30),
        min: Some(0),
        max: Some(3650),
        values: &[],
        description: "记忆召回的时间衰减半衰期（天；0 = 不做时间衰减）",
    },
    SettingSpec {
        key: "memory.recall_min_score",
        kind: SettingKind::Int,
        default: || json!(0),
        min: Some(0),
        max: Some(100_000),
        values: &[],
        description: "长期记忆召回的最低分（0 = 不过滤；分数 = 关键词命中×100 + 实体/别名命中×200 + 时间衰减 0–99 + 类型权重）",
    },
    SettingSpec {
        key: "memory.candidate_ttl_days",
        kind: SettingKind::Int,
        default: || json!(30),
        min: Some(0),
        max: Some(3650),
        values: &[],
        description: "长期记忆候选超过多少天未审阅自动归档为 rejected（0 = 不过期；不删除数据）",
    },
    SettingSpec {
        key: "escalation.tool_args_failures",
        kind: SettingKind::Int,
        default: || json!(3),
        min: Some(0),
        max: Some(20),
        values: &[],
        description: "工具参数连续解析失败多少次后升级（0 = 关闭）",
    },
    SettingSpec {
        key: "tools.disabled",
        kind: SettingKind::Str,
        default: || json!("[]"),
        min: None,
        max: None,
        values: &[],
        description: "被禁用的工具名列表（JSON 字符串数组；对内置/CLI-tool/MCP 工具都生效）",
    },
    SettingSpec {
        key: "tools.policies",
        kind: SettingKind::Str,
        default: || json!("{}"),
        min: None,
        max: None,
        values: &[],
        description: "逐工具策略（JSON 对象）：{工具名:{\"approval\":\"inherit|require|allow\",\"risk\":\"low|medium|high|critical\"}}；覆盖风险档或强制/免除审批（硬拒规则仍优先）",
    },
    SettingSpec {
        key: "tools.approval_rules",
        kind: SettingKind::Str,
        default: || json!("[]"),
        min: None,
        max: None,
        values: &[],
        description: "审批规则（JSON 数组：string / regex / argv 前缀），命中则需要人工批准",
    },
    SettingSpec {
        key: "tools.deny_rules",
        kind: SettingKind::Str,
        default: || {
            json!(
                "[{\"id\":\"deny-rm-root\",\"rule\":{\"kind\":\"regex\",\"pattern\":\"(?i)\\\\brm\\\\s+-rf\\\\s+/(\\\\s|$)\"}}]"
            )
        },
        min: None,
        max: None,
        values: &[],
        description: "硬拒规则（JSON 数组，同审批规则格式；命中直接拒，不进审批）",
    },
    SettingSpec {
        key: "tools.approval_timeout_seconds",
        kind: SettingKind::Int,
        default: || json!(600),
        min: Some(5),
        max: Some(86_400),
        values: &[],
        description: "审批超时（秒）；超时按拒绝处理",
    },
    SettingSpec {
        key: "tools.digest_enabled",
        kind: SettingKind::Bool,
        default: || json!(false),
        min: None,
        max: None,
        values: &[],
        description: "工具输出进 transcript 前先用 digest 角色本地压要点（需绑定 digest 角色）",
    },
    SettingSpec {
        key: "tools.digest_over_bytes",
        kind: SettingKind::Int,
        default: || json!(8192),
        min: Some(256),
        max: Some(1_048_576),
        values: &[],
        description: "超过该字节数的工具输出才做 digest",
    },
    SettingSpec {
        key: "tools.inline_output_bytes",
        kind: SettingKind::Int,
        default: || json!(16_384),
        min: Some(1024),
        max: Some(10_485_760),
        values: &[],
        description: "工具输出进 transcript 的字节上限（超出截断并存证据，可按证据 id 回读）",
    },
    SettingSpec {
        key: "loop.repeat_threshold",
        kind: SettingKind::Int,
        default: || json!(3),
        min: Some(2),
        max: Some(100),
        values: &[],
        description: "同签名同结果连续重复多少次算循环（M4 生效）",
    },
    SettingSpec {
        key: "loop.on_repeat",
        kind: SettingKind::Enum,
        default: || json!("notice"),
        min: None,
        max: None,
        values: &["notice", "pause", "fail"],
        description: "循环命中后的动作（M4 生效）",
    },
    SettingSpec {
        key: "executor.local_min_context_window",
        kind: SettingKind::Int,
        default: || json!(32_000),
        min: Some(8192),
        max: Some(2_097_152),
        values: &[],
        description: "本地 executor 的有效工作窗口下限（小于它拒保存）",
    },
    SettingSpec {
        key: "escalation.enabled",
        kind: SettingKind::Bool,
        default: || json!(true),
        min: None,
        max: None,
        values: &[],
        description: "本地 executor 失败时是否自动处理（M4 生效）",
    },
    SettingSpec {
        key: "escalation.target",
        kind: SettingKind::Enum,
        default: || json!("pause"),
        min: None,
        max: None,
        values: &["pause", "cloud_executor"],
        description: "失败后的目标：paused 等人工（默认，不外发）或升级云端 executor",
    },
    SettingSpec {
        key: "planning.enabled",
        kind: SettingKind::Bool,
        default: || json!(true),
        min: None,
        max: None,
        values: &[],
        description: "运行开始是否让 planner 角色做任务分解（默认开启；未显式绑定 planner 时用当前激活模型兜底）",
    },
    SettingSpec {
        key: "planning.max_nodes",
        kind: SettingKind::Int,
        default: || json!(8),
        min: Some(2),
        max: Some(20),
        values: &[],
        description: "planner 单次计划的最大节点数（2–20；越小越省上下文）",
    },
];

/// 按 key 查规格。
pub fn spec(key: &str) -> Option<&'static SettingSpec> {
    SETTINGS.iter().find(|item| item.key == key)
}

/// 所有已登记 key。
pub fn keys() -> Vec<&'static str> {
    SETTINGS.iter().map(|item| item.key).collect()
}

/// 默认值的 JSON。
pub fn default_value(key: &str) -> Option<Value> {
    spec(key).map(|item| (item.default)())
}

/// 校验一个设置项取值（类型 + 范围 + 枚举）。
pub fn validate(key: &str, value: &Value) -> Result<(), FieldProblem> {
    let Some(item) = spec(key) else {
        return Err(FieldProblem::new(key, format!("未知设置项: {key}")));
    };
    match item.kind {
        SettingKind::Int => {
            let Some(number) = value.as_i64() else {
                return Err(FieldProblem::new(key, "需要整数"));
            };
            if let Some(min) = item.min
                && number < min
            {
                return Err(FieldProblem::new(key, format!("不能小于 {min}")));
            }
            if let Some(max) = item.max
                && number > max
            {
                return Err(FieldProblem::new(key, format!("不能大于 {max}")));
            }
            Ok(())
        }
        SettingKind::Bool => {
            if value.is_boolean() {
                Ok(())
            } else {
                Err(FieldProblem::new(key, "需要 true / false"))
            }
        }
        SettingKind::Enum => {
            let Some(text) = value.as_str() else {
                return Err(FieldProblem::new(key, "需要字符串"));
            };
            if item.values.contains(&text) {
                Ok(())
            } else {
                Err(FieldProblem::new(
                    key,
                    format!("只能是 {} 之一", item.values.join(" / ")),
                ))
            }
        }
        SettingKind::Str => {
            if value.is_string() {
                Ok(())
            } else {
                Err(FieldProblem::new(key, "需要字符串"))
            }
        }
    }
}

/// 交叉校验：一个设置补丁内部要自洽（例如 percent 与 hard_trim_percent）。
pub fn validate_patch(patch: &[(String, Value)]) -> Vec<FieldProblem> {
    let mut problems = Vec::new();
    for (key, value) in patch {
        if let Err(problem) = validate(key, value) {
            problems.push(problem);
        }
    }
    if problems.is_empty() {
        let percent = patch
            .iter()
            .find(|(key, _)| key == "context.compaction.percent")
            .and_then(|(_, value)| value.as_i64());
        let hard = patch
            .iter()
            .find(|(key, _)| key == "context.compaction.hard_trim_percent")
            .and_then(|(_, value)| value.as_i64());
        if let (Some(percent), Some(hard)) = (percent, hard)
            && percent > hard
        {
            problems.push(FieldProblem::new(
                "context.compaction.percent",
                format!("percent({percent}) 不能大于 hard_trim_percent({hard})"),
            ));
        }
    }
    problems
}

/// 读一个设置值的整数形式（带默认值）。
pub fn int_or(value: Option<&Value>, key: &str) -> i64 {
    value
        .and_then(|value| value.as_i64())
        .or_else(|| default_value(key).and_then(|value| value.as_i64()))
        .unwrap_or(0)
}

/// 读一个设置值的布尔形式（带默认值）。
pub fn bool_or(value: Option<&Value>, key: &str) -> bool {
    value
        .and_then(|value| value.as_bool())
        .or_else(|| default_value(key).and_then(|value| value.as_bool()))
        .unwrap_or(false)
}

/// 读一个设置值的字符串形式（带默认值）。
pub fn str_or(value: Option<&Value>, key: &str) -> String {
    value
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .or_else(|| default_value(key).and_then(|value| value.as_str().map(str::to_string)))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn keys_are_unique_and_documents_are_filled() {
        let mut seen = BTreeSet::new();
        for item in SETTINGS {
            assert!(seen.insert(item.key), "重复的 key: {}", item.key);
            assert!(!item.description.is_empty(), "{} 缺少说明", item.key);
            // 默认值自身必须通过校验
            if let Err(problem) = validate(item.key, &(item.default)()) {
                panic!("{} 的默认值不合法: {}", item.key, problem.message);
            }
        }
    }

    #[test]
    fn int_ranges_are_enforced() {
        assert!(validate("context.compaction.percent", &json!(80)).is_ok());
        assert!(validate("context.compaction.percent", &json!(1)).is_ok());
        assert!(validate("context.compaction.percent", &json!(95)).is_ok());
        let error = validate("context.compaction.percent", &json!(96)).unwrap_err();
        assert_eq!(error.field, "context.compaction.percent");
        assert!(error.message.contains("95"), "{}", error.message);
        assert!(validate("context.compaction.percent", &json!(0)).is_err());
        assert!(
            validate("context.compaction.percent", &json!("80")).is_err(),
            "字符串应被拒"
        );
    }

    #[test]
    fn enums_and_bools_are_checked() {
        assert!(validate("tools.allow_risk", &json!("medium")).is_ok());
        let error = validate("tools.allow_risk", &json!("extreme")).unwrap_err();
        assert!(error.message.contains("medium"), "{}", error.message);
        assert!(validate("tools.digest_enabled", &json!(false)).is_ok());
        assert!(validate("tools.digest_enabled", &json!("true")).is_err());
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let error = validate("nope.key", &json!(1)).unwrap_err();
        assert!(error.message.contains("未知设置项"), "{}", error.message);
        assert!(spec("nope.key").is_none());
    }

    #[test]
    fn patch_validation_catches_cross_field_conflicts() {
        let patch = vec![
            ("context.compaction.percent".to_string(), json!(90)),
            (
                "context.compaction.hard_trim_percent".to_string(),
                json!(80),
            ),
        ];
        let problems = validate_patch(&patch);
        assert!(
            problems
                .iter()
                .any(|problem| problem.message.contains("hard_trim_percent")),
            "{problems:?}"
        );

        let ok = vec![
            ("context.compaction.percent".to_string(), json!(70)),
            (
                "context.compaction.hard_trim_percent".to_string(),
                json!(95),
            ),
        ];
        assert!(validate_patch(&ok).is_empty());
    }

    #[test]
    fn accessors_fall_back_to_defaults() {
        assert_eq!(int_or(None, "context.compaction.percent"), 80);
        assert_eq!(int_or(Some(&json!(70)), "context.compaction.percent"), 70);
        assert!(!bool_or(None, "tools.digest_enabled"));
        assert!(bool_or(Some(&json!(true)), "tools.digest_enabled"));
        assert_eq!(str_or(None, "tools.allow_risk"), "medium");
        assert_eq!(str_or(Some(&json!("high")), "tools.allow_risk"), "high");
        assert_eq!(keys().len(), SETTINGS.len());
    }

    #[test]
    fn default_of_compaction_percent_matches_wind_pi() {
        assert_eq!(default_value("context.compaction.percent"), Some(json!(80)));
        assert_eq!(
            default_value("context.compaction.keep_recent_tokens"),
            Some(json!(6_000))
        );
    }
}
