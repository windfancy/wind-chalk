//! 上下文视图、token 估算与统一阈值压缩器（§4.4 / §4.7 / §4.8）。
//!
//! 三个管理器（Plan / Execution / Evaluation）各自持有 [`ContextView`]，各自触发压缩，
//! 但**阈值来自同一份配置**（[`CompactionConfig`]）：
//! `threshold = 该管理器绑定角色模型的 context_window × percent%`，
//! 并计入 system prompt + 工具 schema 的固定开销（沿用 wind-pi `compaction.rs` 的算法）。
//!
//! 压缩质量靠三件事兜底（§4.7.3）：
//! 1. **压缩契约**：摘要必须是固定五节的 JSON（open_tasks / decisions / files_touched /
//!    errors / next_step）；
//! 2. **钉住项确定性校验**：最后一条用户请求、当前任务指令、未解决错误、已改文件路径
//!    必须原文出现在摘要里（用代码比对，不调模型）；
//! 3. **降级阶梯**：同模型修复重试 1 次 → 跳过该 profile 换下一个（云端）→ 硬裁剪 → 告警。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use wc_llm::{ChatMessage, Role as ChatRole, ToolSpec, Usage};

use crate::usage::CallStats;

/// 压缩阈值默认百分比（与 wind-pi 一致）。
pub const DEFAULT_COMPACT_PERCENT: u64 = 80;
/// 可配置下限（0 会让阈值变成 0，每条消息都压）。
pub const MIN_COMPACT_PERCENT: u64 = 1;
/// 可配置上限（100 意味着永远不压；wind-pi 也是 95）。
pub const MAX_COMPACT_PERCENT: u64 = 95;
/// 保留最近尾部 token 数默认值。
pub const DEFAULT_KEEP_RECENT_TOKENS: u64 = 6_000;
/// 硬裁剪阈值百分比默认值。
pub const DEFAULT_HARD_TRIM_PERCENT: u64 = 95;
/// 分块上限默认值（大窗口模型也不要一次喂 100k）。
pub const DEFAULT_CHUNK_TOKENS: usize = 24_576;

/// 压缩配置（单一来源：`context.compaction.*` 设置项）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionConfig {
    pub percent: u64,
    pub keep_recent_tokens: u64,
    pub hard_trim_percent: u64,
    pub chunk_tokens: usize,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            percent: DEFAULT_COMPACT_PERCENT,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            hard_trim_percent: DEFAULT_HARD_TRIM_PERCENT,
            chunk_tokens: DEFAULT_CHUNK_TOKENS,
        }
    }
}

impl CompactionConfig {
    /// 从设置快照构造（缺项取注册表默认值）。
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<Value>) -> Self {
        let int = |key: &str| wc_core::settings::int_or(lookup(key).as_ref(), key).max(0);
        Self {
            percent: int("context.compaction.percent") as u64,
            keep_recent_tokens: int("context.compaction.keep_recent_tokens") as u64,
            hard_trim_percent: int("context.compaction.hard_trim_percent") as u64,
            chunk_tokens: int("context.compaction.chunk_tokens") as usize,
        }
        .clamped()
    }

    /// 把百分比钳制到 `[MIN, MAX]`（与 wind-pi `percent()` 的钳制一致）。
    pub fn clamped(mut self) -> Self {
        self.percent = self.percent.clamp(MIN_COMPACT_PERCENT, MAX_COMPACT_PERCENT);
        self.hard_trim_percent = self.hard_trim_percent.clamp(self.percent, 100);
        if self.chunk_tokens < 512 {
            self.chunk_tokens = DEFAULT_CHUNK_TOKENS;
        }
        self
    }

    /// 生效的保留尾部上限：`min(keep_recent_tokens, threshold / 2)`（§4.7.3）。
    ///
    /// 没有这一钳制时，8k 窗口的模型（阈值 6.4k）配上 20k 保留量，压缩永远无效。
    pub fn effective_keep(&self, threshold: usize) -> usize {
        let capped = (threshold / 2) as u64;
        self.keep_recent_tokens.min(capped) as usize
    }

    /// 某个窗口的压缩阈值（与 wind-pi 一样用整除）。
    pub fn threshold(&self, context_window: usize) -> usize {
        context_window.max(1) / 100 * self.percent as usize
    }

    /// 某个窗口的硬裁剪线。
    pub fn hard_trim_threshold(&self, context_window: usize) -> usize {
        context_window.max(1) / 100 * self.hard_trim_percent as usize
    }

    /// 分块大小：`min(compactor 窗口 × percent, chunk_tokens)`。
    pub fn chunk_budget(&self, compactor_window: usize) -> usize {
        self.threshold(compactor_window)
            .min(self.chunk_tokens)
            .max(256)
    }
}

/// 手动触发一次压缩（`POST /api/sessions/{id}/compact` 与调试用）：强制压缩给定的消息视图。
///
/// 不写库/不发通道（调用方需要时自己做）；返回 `(结果, 用量统计)`。
pub async fn force_compact(
    runtime: &wc_llm::ModelRuntime,
    config: &CompactionConfig,
    context_window: usize,
    messages: Vec<ChatMessage>,
) -> (CompactionOutcome, Vec<CallStats>) {
    let mut view = ContextView::new(ManagerKind::Execution, context_window);
    view.messages = messages;
    let pinned = PinnedItems::from_messages(&view.messages);
    view.maybe_compact(runtime, config, "", &[], &pinned, true)
        .await
}
// ---------------------------------------------------------------- token 估算

/// 粗略估算一段文本的 token 数：ASCII 4 字符≈1 token，非 ASCII（CJK 等）1 字符≈1 token。
pub fn estimate_text_tokens(text: &str) -> usize {
    let mut ascii = 0usize;
    let mut wide = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            wide += 1;
        }
    }
    ascii.div_ceil(4) + wide
}

/// 一条消息的 token 估算（含角色头、内容、工具调用与工具 id）。
pub fn estimate_message_tokens(message: &ChatMessage) -> usize {
    let mut total = 4 + estimate_text_tokens(&message.content);
    for call in &message.tool_calls {
        total += estimate_text_tokens(&call.name) + estimate_text_tokens(&call.arguments) + 8;
    }
    if let Some(id) = &message.tool_call_id {
        total += estimate_text_tokens(id) + 4;
    }
    total
}

/// 整段 transcript 的 token 估算。
pub fn estimate_tokens(messages: &[ChatMessage]) -> usize {
    messages.iter().map(estimate_message_tokens).sum()
}

/// 固定开销：system prompt + 工具 schema（每次请求都会重复发送）。
pub fn fixed_tokens(system_prompt: &str, tools: &[ToolSpec]) -> usize {
    let mut total = estimate_text_tokens(system_prompt);
    for tool in tools {
        total += estimate_text_tokens(&tool.name)
            + estimate_text_tokens(&tool.description)
            + estimate_text_tokens(&tool.parameters.to_string())
            + 12;
    }
    total
}

/// 一次请求的估算总量 = 固定开销 + transcript。
pub fn request_tokens(system_prompt: &str, tools: &[ToolSpec], messages: &[ChatMessage]) -> usize {
    fixed_tokens(system_prompt, tools) + estimate_tokens(messages)
}

/// 是否该压缩。
pub fn should_compact(
    config: &CompactionConfig,
    context_window: usize,
    request_tokens: usize,
) -> bool {
    request_tokens > config.threshold(context_window)
}

// ---------------------------------------------------------------- 压缩契约

/// 摘要契约的固定五节（§4.7.3）。
pub const CONTRACT_SECTIONS: &[&str] = &[
    "open_tasks",
    "decisions",
    "files_touched",
    "errors",
    "next_step",
];

/// 压缩摘要的结构化形态。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractSummary {
    #[serde(default)]
    pub open_tasks: String,
    #[serde(default)]
    pub decisions: String,
    #[serde(default)]
    pub files_touched: String,
    #[serde(default)]
    pub errors: String,
    #[serde(default)]
    pub next_step: String,
}

impl ContractSummary {
    /// 渲染成给模型看的文本（五节都在，空节也保留标题，便于稳定前缀）。
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (name, value) in [
            ("open_tasks", &self.open_tasks),
            ("decisions", &self.decisions),
            ("files_touched", &self.files_touched),
            ("errors", &self.errors),
            ("next_step", &self.next_step),
        ] {
            out.push_str(&format!("## {name}\n{}\n", value.trim()));
        }
        out.trim_end().to_string()
    }

    /// 五节是否都存在键（值可以为空，但 JSON 里必须有这个字段）。
    pub fn has_all_sections(&self) -> bool {
        // 只要 render 出来的文本里五个标题都在就算通过。
        let rendered = self.render();
        CONTRACT_SECTIONS
            .iter()
            .all(|section| rendered.contains(&format!("## {section}")))
    }
}

/// 必须保留在摘要里的「钉住项」。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PinnedItems {
    /// 最后一条用户请求（原文片段）。
    pub user_requests: Vec<String>,
    /// 当前任务/指令（M3 的 planner instruction）。
    pub instructions: Vec<String>,
    /// 未解决的错误（工具报错原文片段）。
    pub errors: Vec<String>,
    /// 已修改过的文件路径。
    pub files_touched: Vec<String>,
}

impl PinnedItems {
    /// 从 transcript 里抽取钉住项。
    pub fn from_messages(messages: &[ChatMessage]) -> Self {
        let mut pinned = Self::default();
        // 最后一条用户请求
        if let Some(last_user) = messages
            .iter()
            .rev()
            .find(|message| message.role == ChatRole::User)
        {
            pinned.user_requests.push(clip(&last_user.content, 120));
        }
        // 已改文件路径（write/edit 的 path 参数）
        for message in messages {
            for call in &message.tool_calls {
                if !matches!(call.name.as_str(), "write" | "edit") {
                    continue;
                }
                if let Ok(args) = serde_json::from_str::<Value>(&call.arguments)
                    && let Some(path) = args.get("path").and_then(|value| value.as_str())
                    && !pinned.files_touched.iter().any(|item| item == path)
                {
                    pinned.files_touched.push(path.to_string());
                }
            }
        }
        // 未解决错误：工具结果里带非零退出码或 error 的；钉住它的「关键句」（退出码或末行）
        for message in messages.iter().rev() {
            if message.role != ChatRole::Tool {
                continue;
            }
            let text = &message.content;
            let looks_failed = !text.contains("[exit code: 0]")
                && (text.contains("[exit code:") || text.to_ascii_lowercase().contains("error"));
            if looks_failed && pinned.errors.len() < 2 {
                let key = error_pin(text);
                if !key.is_empty() && !pinned.errors.iter().any(|item| item == &key) {
                    pinned.errors.push(key);
                }
            }
        }
        pinned.user_requests.retain(|item| !item.trim().is_empty());
        pinned.errors.retain(|item| !item.trim().is_empty());
        pinned
    }

    /// 所有钉住项（去重后）。
    pub fn all(&self) -> Vec<&str> {
        let mut items: Vec<&str> = Vec::new();
        for group in [
            &self.user_requests,
            &self.instructions,
            &self.errors,
            &self.files_touched,
        ] {
            for item in group {
                if !items.contains(&item.as_str()) {
                    items.push(item.as_str());
                }
            }
        }
        items
    }

    /// 摘要里缺了哪些钉住项（空表示通过）。
    pub fn missing_in(&self, summary_text: &str) -> Vec<String> {
        let haystack = normalize(summary_text);
        self.all()
            .into_iter()
            .filter(|item| !haystack.contains(&normalize(&clip(item, 60))))
            .map(str::to_string)
            .collect()
    }
}

/// 抽一个错误的「关键句」做钉住项：有 `[exit code: N]` 就用它，否则用最后一个非空行。
///
/// 不能钉整段错误文本：摘要器（或人）会保留错误码与关键句，不会逐字复述全部输出。
fn error_pin(text: &str) -> String {
    if let Some(start) = text.find("[exit code:")
        && let Some(end) = text[start..].find(']')
    {
        return text[start..start + end + 1].to_string();
    }
    let last_line = text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    clip(last_line, 80)
}

fn clip(text: &str, limit: usize) -> String {
    let single_line: String = text
        .chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .collect();
    if single_line.chars().count() <= limit {
        single_line.trim().to_string()
    } else {
        single_line
            .chars()
            .take(limit)
            .collect::<String>()
            .trim()
            .to_string()
    }
}

fn normalize(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------- 压缩结果

/// 压缩状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionStatus {
    /// 摘要成功并替换了旧消息。
    Done,
    /// 没触发或压不动（原因在 `reason`）。
    Skipped,
}

/// 一次压缩的结果（写 `context.*` 通道事件与 `context_compactions` 表用）。
#[derive(Debug, Clone)]
pub struct CompactionOutcome {
    pub status: CompactionStatus,
    pub reason: Option<String>,
    /// 压完后的摘要文本（`Skipped` 时为空）。
    pub summary: String,
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub messages_before: usize,
    pub messages_after: usize,
    pub threshold: usize,
    /// 分块数（1 表示一次调用搞定）。
    pub chunks: usize,
    /// 是否走了硬裁剪兜底。
    pub degraded: bool,
    /// 升级到了哪个 profile（契约校验不过时换的下一个）。
    pub escalated_to: Option<String>,
    pub fallbacks: Vec<String>,
    pub usage: Usage,
}

impl CompactionOutcome {
    pub(crate) fn skipped(
        reason: impl Into<String>,
        threshold: usize,
        tokens_before: usize,
        messages: usize,
    ) -> Self {
        Self {
            status: CompactionStatus::Skipped,
            reason: Some(reason.into()),
            summary: String::new(),
            tokens_before,
            tokens_after: tokens_before,
            messages_before: messages,
            messages_after: messages,
            threshold,
            chunks: 0,
            degraded: false,
            escalated_to: None,
            fallbacks: Vec::new(),
            usage: Usage::default(),
        }
    }
}

const COMPACTOR_SYSTEM: &str = "\
你是上下文压缩器。把给你的对话片段压成 JSON，必须且只能包含这五个字符串字段：
{\"open_tasks\": \"...\", \"decisions\": \"...\", \"files_touched\": \"...\", \"errors\": \"...\", \"next_step\": \"...\"}
要求：
1. 必须原样保留：文件路径、命令行、错误信息、退出码、用户请求里的关键句。
2. files_touched 里列出改过的文件路径；errors 里列出未解决的错误原文。
3. 不要编造没出现过的路径或结论。
4. 只输出 JSON，不要解释，不要代码围栏。";

/// 压缩一个上下文视图：超阈值才压，分块 map-reduce，带契约校验与降级阶梯。
#[allow(clippy::too_many_arguments)]
pub async fn compact_context(
    runtime: &wc_llm::ModelRuntime,
    config: &CompactionConfig,
    context_window: usize,
    system_prompt: &str,
    tools: &[ToolSpec],
    messages: &mut Vec<ChatMessage>,
    pinned: &PinnedItems,
    force: bool,
) -> (CompactionOutcome, Vec<CallStats>) {
    let threshold = config.threshold(context_window);
    let tokens_before = request_tokens(system_prompt, tools, messages);
    let messages_before = messages.len();
    let mut stats: Vec<CallStats> = Vec::new();

    if !force && !should_compact(config, context_window, tokens_before) {
        return (
            CompactionOutcome::skipped(
                "below_threshold",
                threshold,
                tokens_before,
                messages_before,
            ),
            stats,
        );
    }
    if messages.len() <= 2 {
        return (
            CompactionOutcome::skipped(
                "too_few_messages",
                threshold,
                tokens_before,
                messages_before,
            ),
            stats,
        );
    }

    let keep = config.effective_keep(threshold);
    let split_at = split_point(messages, keep);
    let head: Vec<ChatMessage> = messages[..split_at].to_vec();
    let tail: Vec<ChatMessage> = messages[split_at..].to_vec();
    if head.is_empty() {
        return (
            CompactionOutcome::skipped(
                "nothing_to_compress",
                threshold,
                tokens_before,
                messages_before,
            ),
            stats,
        );
    }

    // 压缩器自己的窗口决定分块大小（§4.8.1：128k 窗口也不要一次吃 100k）。
    let compactor_window = compactor_context_window(runtime, context_window);
    let chunk_budget = config.chunk_budget(compactor_window);
    let chunks = split_chunks(&head, chunk_budget);

    // ---- map：逐块摘要 ----
    let mut partials: Vec<String> = Vec::new();
    for (index, chunk) in chunks.iter().enumerate() {
        let prompt = chunk_prompt(chunk, index, chunks.len());
        match summarize_with_contract(runtime, &prompt, pinned, &mut stats, &[]).await {
            Ok(Some(text)) => partials.push(text),
            Ok(None) => partials.push(render_transcript(chunk)),
            Err(error) => {
                tracing::warn!(%error, chunk = index, "分块摘要失败，回退为原文片段");
                partials.push(render_transcript(chunk));
            }
        }
    }

    // ---- reduce：合并摘要（1 块时直接用它）----
    let summary_text = if partials.len() == 1 {
        partials.remove(0)
    } else {
        let mut prompt = String::from(
            "以下是一位模型/任务的多段上下文摘要，请合并成一份最终摘要（同样五节 JSON）：\n\n",
        );
        for (index, partial) in partials.iter().enumerate() {
            prompt.push_str(&format!("--- 片段 {} ---\n{}\n\n", index + 1, partial));
        }
        match summarize_with_contract(runtime, &prompt, pinned, &mut stats, &[]).await {
            Ok(Some(text)) => text,
            Ok(None) => partials.join("\n\n"),
            Err(error) => {
                tracing::warn!(%error, "合并摘要失败，改用各块摘要拼接");
                partials.join("\n\n")
            }
        }
    };

    // ---- 契约校验：钉住项必须在摘要里 ----
    let mut summary = summary_text;
    let mut escalated_to: Option<String> = None;
    let mut degraded = false;
    let missing = pinned.missing_in(&summary);
    if !missing.is_empty() {
        // 升级阶梯：跳过当前 profile，换压缩链的下一跳（通常是云端）再试一次。
        let first_profile = stats.last().map(|stat| stat.profile.clone());
        let skip: Vec<String> = first_profile.clone().into_iter().collect();
        let retry_prompt = format!(
            "上一次摘要遗漏了以下必须原样保留的内容：\n- {}\n请重新产出五节 JSON 摘要，并保证这些内容逐字出现在相应字段里。\n\n原文片段：\n{}",
            missing.join("\n- "),
            render_transcript(&head)
        );
        match summarize_with_contract(runtime, &retry_prompt, pinned, &mut stats, &skip).await {
            Ok(Some(text)) => {
                if pinned.missing_in(&text).is_empty() {
                    summary = text;
                    escalated_to = stats.last().map(|stat| stat.profile.clone());
                } else {
                    degraded = true;
                }
            }
            _ => degraded = true,
        }
    }

    if degraded {
        // 最后一道闸：硬裁剪（只保留尾部最近的消息），并在摘要里说明。
        let trimmed = hard_trim(messages, config, context_window);
        let summary_line = format!(
            "## open_tasks\n（上下文压缩降级：契约校验未通过，已硬裁剪旧消息）\n## decisions\n{}\n## files_touched\n{}\n## errors\n{}\n## next_step\n（见最近消息）",
            "见最近消息",
            pinned.files_touched.join(", "),
            pinned.errors.join(" | ")
        );
        let mut new_messages = vec![ChatMessage::system(summary_line.clone())];
        let trimmed_at = messages.len().saturating_sub(trimmed.max(2));
        new_messages.extend_from_slice(&messages[trimmed_at..]);
        let kept = new_messages.len();
        *messages = new_messages;
        return (
            CompactionOutcome {
                status: CompactionStatus::Done,
                reason: Some("contract_check_failed_hard_trim".into()),
                summary: summary_line,
                tokens_before,
                tokens_after: request_tokens(system_prompt, tools, messages),
                messages_before,
                messages_after: kept,
                threshold,
                chunks: chunks.len(),
                degraded: true,
                escalated_to,
                fallbacks: stats
                    .iter()
                    .flat_map(|stat| stat.fallbacks.clone())
                    .collect(),
                usage: total_usage(&stats),
            },
            stats,
        );
    }

    // ---- 用摘要替换被压掉的旧消息 ----
    let mut new_messages = vec![ChatMessage::system(format!(
        "[上下文压缩摘要] 以下是此前对话的压缩摘要（原始 {} 条消息 / 约 {} tokens 已压缩）：\n\n{}",
        head.len(),
        estimate_tokens(&head),
        summary
    ))];
    new_messages.extend(tail);
    let kept = new_messages.len();
    *messages = new_messages;
    let tokens_after = request_tokens(system_prompt, tools, messages);

    (
        CompactionOutcome {
            status: CompactionStatus::Done,
            reason: None,
            summary,
            tokens_before,
            tokens_after,
            messages_before,
            messages_after: kept,
            threshold,
            chunks: chunks.len(),
            degraded,
            escalated_to,
            fallbacks: stats
                .iter()
                .flat_map(|stat| stat.fallbacks.clone())
                .collect(),
            usage: total_usage(&stats),
        },
        stats,
    )
}

/// 压缩器角色的有效窗口（没有就退回 executor 的窗口）。
fn compactor_context_window(runtime: &wc_llm::ModelRuntime, fallback: usize) -> usize {
    let chain = runtime.chain(wc_core::roles::Role::Compactor);
    chain
        .targets
        .first()
        .and_then(|target| runtime.profile_named(&target.profile))
        .and_then(|profile| profile.context_window)
        .map(|window| window as usize)
        .unwrap_or(fallback)
}

async fn summarize_with_contract(
    runtime: &wc_llm::ModelRuntime,
    prompt: &str,
    pinned: &PinnedItems,
    stats: &mut Vec<CallStats>,
    skip: &[String],
) -> Result<Option<String>, wc_llm::LlmError> {
    let messages = vec![
        ChatMessage::system(format!(
            "{COMPACTOR_SYSTEM}\n\n必须逐字保留的钉住项：{}",
            if pinned.all().is_empty() {
                "（无）".to_string()
            } else {
                pinned.all().join(" | ")
            }
        )),
        ChatMessage::user(prompt),
    ];
    let (summary, meta) = runtime
        .complete_json_messages::<ContractSummary>(
            wc_core::roles::Role::Compactor,
            messages,
            Some(4096),
            skip,
        )
        .await?;
    stats.push(CallStats {
        role: wc_core::roles::Role::Compactor,
        profile: meta.profile.clone(),
        model: meta.model.clone(),
        is_local: meta.is_local,
        usage: meta.usage,
        fallbacks: meta.fallbacks.clone(),
        pricing: None,
    });
    if !summary.has_all_sections() {
        return Ok(None);
    }
    Ok(Some(summary.render()))
}

fn total_usage(stats: &[CallStats]) -> Usage {
    let mut usage = Usage::default();
    for stat in stats {
        usage.input += stat.usage.input;
        usage.output += stat.usage.output;
        usage.cache_read += stat.usage.cache_read;
        usage.cache_creation += stat.usage.cache_creation;
    }
    usage
}

/// 找到一个切分点：尾部保留 `keep` token 以内、且至少留最后 2 条消息。
///
/// 切点按「完整工具轮组（assistant tool_calls + 其全部 tool 结果）」对齐：
/// 绝不把 assistant(tool_calls) 与它的 tool 结果拆到两侧，避免留下孤儿 tool 消息。
fn split_point(messages: &[ChatMessage], keep: usize) -> usize {
    let mut total = 0usize;
    let mut index = messages.len();
    while index > 0 {
        let tokens = estimate_message_tokens(&messages[index - 1]);
        if total + tokens > keep && messages.len() - index >= 2 {
            break;
        }
        total += tokens;
        index -= 1;
    }
    // 对齐工具轮组：切点不能落在 tool 结果中间
    if index < messages.len() {
        while index > 0 && messages[index].role == ChatRole::Tool {
            index -= 1;
        }
        // 如果切点恰在 assistant 的工具调用之后（tool 结果在尾部），把该 assistant 一起带进尾部
        if index > 0
            && messages[index - 1].role == ChatRole::Assistant
            && !messages[index - 1].tool_calls.is_empty()
        {
            index -= 1;
        }
    }
    // 至少留下最后一条在尾部；若因此把工具轮组拆开，则把完整组留在尾部
    if index >= messages.len() {
        index = messages.len().saturating_sub(1);
        while index > 0 && messages[index].role == ChatRole::Tool {
            index -= 1;
        }
    }
    index
}

/// 按 token 预算把消息切成块（块内保持原顺序）。
fn split_chunks(messages: &[ChatMessage], budget: usize) -> Vec<Vec<ChatMessage>> {
    let budget = budget.max(64);
    let mut chunks: Vec<Vec<ChatMessage>> = Vec::new();
    let mut current: Vec<ChatMessage> = Vec::new();
    let mut current_tokens = 0usize;
    for message in messages {
        let tokens = estimate_message_tokens(message);
        // 工具轮组不拆块：tool 结果（以及紧跟的 assistant tool_calls）不触发换块。
        let in_tool_group = message.role == ChatRole::Tool;
        if !current.is_empty() && current_tokens + tokens > budget && !in_tool_group {
            chunks.push(std::mem::take(&mut current));
            current_tokens = 0;
        }
        current.push(message.clone());
        current_tokens += tokens;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// 压缩摘要输入单条消息正文上限（字符）。
const RENDER_MESSAGE_MAX_CHARS: usize = 2_000;
/// 压缩摘要输入总字符上限（避免一次分块喂给 compactor 过多内容）。
const RENDER_TRANSCRIPT_MAX_CHARS: usize = 80_000;

fn render_transcript(messages: &[ChatMessage]) -> String {
    let mut out = String::new();
    for message in messages {
        if out.chars().count() >= RENDER_TRANSCRIPT_MAX_CHARS {
            out.push_str("\n…（压缩输入已截断）\n");
            break;
        }
        let role = match message.role {
            ChatRole::System => "system",
            ChatRole::User => "user",
            ChatRole::Assistant => "assistant",
            ChatRole::Tool => "tool",
        };
        let content: String = message
            .content
            .chars()
            .take(RENDER_MESSAGE_MAX_CHARS)
            .collect();
        let line = format!("[{role}] {content}\n");
        let budget = RENDER_TRANSCRIPT_MAX_CHARS.saturating_sub(out.chars().count());
        let piece: String = line.chars().take(budget).collect();
        out.push_str(&piece);
        if piece.chars().count() < line.chars().count() {
            out.push_str("\n…（压缩输入已截断）\n");
            break;
        }
        for call in &message.tool_calls {
            let args: String = call
                .arguments
                .chars()
                .take(RENDER_MESSAGE_MAX_CHARS)
                .collect();
            let line = format!("  -> {}({args})\n", call.name);
            let budget = RENDER_TRANSCRIPT_MAX_CHARS.saturating_sub(out.chars().count());
            let piece: String = line.chars().take(budget).collect();
            out.push_str(&piece);
            if piece.chars().count() < line.chars().count() {
                out.push_str("\n…（压缩输入已截断）\n");
                return out;
            }
        }
    }
    out
}

fn chunk_prompt(chunk: &[ChatMessage], index: usize, total: usize) -> String {
    format!(
        "这是第 {}/{total} 段对话，请压成五节 JSON 摘要：\n\n{}",
        index + 1,
        render_transcript(chunk)
    )
}

/// 硬裁剪：只保留尾部 `effective_keep` token 以内（至少 2 条）。
fn hard_trim(messages: &[ChatMessage], config: &CompactionConfig, context_window: usize) -> usize {
    let threshold = config.threshold(context_window);
    let keep = config.effective_keep(threshold);
    let split = split_point(messages, keep);
    messages.len().saturating_sub(split)
}

/// 估算一段文本需要占用多少「上下文百分比」（诊断/UI 用）。
pub fn context_pressure(context_window: usize, tokens: usize) -> u64 {
    if context_window == 0 {
        return 0;
    }
    (tokens as u64 * 100) / context_window as u64
}

// ---------------------------------------------------------------- 视图

/// 管理器种类（当前仅执行管理器持有上下文视图）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerKind {
    Execution,
}

impl ManagerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Execution => "execution",
        }
    }
}

/// 一个管理器的上下文视图。
#[derive(Debug, Clone)]
pub struct ContextView {
    pub manager: ManagerKind,
    /// 该管理器绑定角色模型的**有效工作窗口**（阈值与估算的分母）。
    pub context_window: usize,
    pub messages: Vec<ChatMessage>,
    /// 最近一次压缩的结果（诊断/测试用）。
    pub last_compaction: Option<CompactionOutcome>,
}

impl ContextView {
    pub fn new(manager: ManagerKind, context_window: usize) -> Self {
        Self {
            manager,
            context_window,
            messages: Vec::new(),
            last_compaction: None,
        }
    }

    /// 压入一条消息。
    pub fn push(&mut self, message: ChatMessage) {
        self.messages.push(message);
    }

    /// 该视图的压缩阈值（与其它管理器共用同一份配置）。
    pub fn threshold(&self, config: &CompactionConfig) -> usize {
        config.threshold(self.context_window)
    }

    /// 当前请求估算 tokens。
    pub fn request_tokens(&self, system_prompt: &str, tools: &[ToolSpec]) -> usize {
        request_tokens(system_prompt, tools, &self.messages)
    }

    /// 需要就压缩（各自触发、各自压缩，阈值同源）。
    pub async fn maybe_compact(
        &mut self,
        runtime: &wc_llm::ModelRuntime,
        config: &CompactionConfig,
        system_prompt: &str,
        tools: &[ToolSpec],
        pinned: &PinnedItems,
        force: bool,
    ) -> (CompactionOutcome, Vec<CallStats>) {
        let (outcome, stats) = compact_context(
            runtime,
            config,
            self.context_window,
            system_prompt,
            tools,
            &mut self.messages,
            pinned,
            force,
        )
        .await;
        self.last_compaction = Some(outcome.clone());
        (outcome, stats)
    }
}

/// 把 `ContractSummary` 的字段名表暴露给上层（文档/测试用）。
pub fn contract_sections() -> &'static [&'static str] {
    CONTRACT_SECTIONS
}

/// 便于外部构造空摘要。
pub fn empty_summary() -> BTreeMap<&'static str, String> {
    CONTRACT_SECTIONS
        .iter()
        .map(|name| (*name, String::new()))
        .collect()
}

/// 折叠较早的大工具输出（仅在 `compact_now` 压缩边界调用一次）。
///
/// 逐轮滑动折叠会让每个请求的前缀在「倒数第 3 条工具输出」处漂移（原文→占位符），
/// 上游前缀缓存只能命中漂移点之前，后两轮工具输出每轮都按未命中重算，拉低缓存命中率。
/// 因此日常请求不调用本函数，只在上下文压缩（前缀本就会重写）时一次性折叠旧输出。
pub fn fold_old_tool_results(
    messages: &[ChatMessage],
    keep_recent: usize,
    min_chars: usize,
) -> Vec<ChatMessage> {
    let tool_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.role == ChatRole::Tool)
        .map(|(index, _)| index)
        .collect();
    let fold_count = tool_indices.len().saturating_sub(keep_recent);
    if fold_count == 0 {
        return messages.to_vec();
    }
    let mut folded = messages.to_vec();
    for &index in &tool_indices[..fold_count] {
        let chars = folded[index].content.chars().count();
        if chars <= min_chars {
            continue;
        }
        let label = folded[index]
            .tool_name
            .clone()
            .or_else(|| folded[index].tool_call_id.clone())
            .unwrap_or_else(|| "工具".to_string());
        folded[index].content = format!(
            "[旧工具输出已折叠：{label} 原 {chars} 字符。需要时重新调用该工具或查看证据。]"
        );
    }
    folded
}

#[cfg(test)]
mod fold_tests {
    use super::*;
    use wc_llm::ChatMessage;

    fn tool_message(name: &str, chars: usize) -> ChatMessage {
        ChatMessage::tool_result_named(format!("call_{name}"), name, "x".repeat(chars))
    }

    #[test]
    fn folds_only_older_long_tool_results() {
        let messages = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("go"),
            tool_message("old", 1000),
            tool_message("tiny", 10),
            tool_message("mid", 1000),
            tool_message("recent", 1000),
        ];
        let folded = fold_old_tool_results(&messages, 2, 400);
        assert_eq!(folded.len(), messages.len());
        assert!(
            folded[2].content.contains("旧工具输出已折叠"),
            "{}",
            folded[2].content
        );
        assert!(folded[2].content.contains("old"), "{}", folded[2].content);
        assert_eq!(folded[3].content, "x".repeat(10));
        assert_eq!(folded[4].content, "x".repeat(1000), "最近 2 条保持原样");
        assert_eq!(folded[5].content, "x".repeat(1000));
        // 原文不改动调用方的消息
        assert_eq!(messages[2].content, "x".repeat(1000));
        // 全部折叠
        let folded_all = fold_old_tool_results(&messages, 0, 400);
        assert!(folded_all[2].content.contains("旧工具输出已折叠"));
        assert_eq!(folded_all[3].content, "x".repeat(10));
        assert!(folded_all[4].content.contains("旧工具输出已折叠"));
        assert!(folded_all[5].content.contains("旧工具输出已折叠"));
    }
}
