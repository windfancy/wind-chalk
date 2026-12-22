//! 验收评估（M3）：确定性验收（`Command` / `Artifact`）+ `judge` 语义判定（仅 `Manual`）。
//!
//! 规则（§4.5 / §10 M3）：
//! - **确定性优先**：`Command` / `Artifact` 走工具/文件系统执行，结果不可被 judge 推翻；
//! - judge 只在 `Manual` 上启用，且其 `evidence_refs` 必须全部能在**本次运行的证据表**里找到，
//!   任一引用无效或没有引用 → 判定按 `passed=false` 处理（「无有效证据引用不得通过」）；
//! - `Deferred` 不自证：保持未验证（等后续 Check 节点或人工）；
//! - judge 不可用（未显式绑定 `judge` 角色 / 调用失败）→ `verified=false`，不猜测。

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use wc_core::roles::Role;
use wc_llm::ModelRuntime;
use wc_tools::{ScopeError, ToolContext, ToolRegistry, ToolStatus, resolve_in_scope};

use crate::plan::{Acceptance, NodeStatus, Plan};
use crate::usage::CallStats;

/// 证据单文件上限（超过只存头部并标 `truncated`）。
pub const MAX_EVIDENCE_BYTES: usize = 1024 * 1024;

/// 判定来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictSource {
    Deterministic,
    Judge,
}

impl VerdictSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deterministic => "deterministic",
            Self::Judge => "judge",
        }
    }
}

/// 一次验收判定（写 `evaluations` 表 + `plan_nodes.verdict_json` + `eval.*` 通道事件）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub criterion_id: String,
    pub passed: bool,
    /// `false` = 没能判定（judge 不可用 / 被拒绝 / 超时 / Deferred）。
    pub verified: bool,
    pub source: VerdictSource,
    pub evidence_refs: Vec<String>,
    pub reason: String,
}

impl Verdict {
    fn deterministic(criterion_id: &str, passed: bool, reason: impl Into<String>) -> Self {
        Self {
            criterion_id: criterion_id.to_string(),
            passed,
            verified: true,
            source: VerdictSource::Deterministic,
            evidence_refs: Vec::new(),
            reason: reason.into(),
        }
    }

    fn unverified(criterion_id: &str, source: VerdictSource, reason: impl Into<String>) -> Self {
        Self {
            criterion_id: criterion_id.to_string(),
            passed: false,
            verified: false,
            source,
            evidence_refs: Vec::new(),
            reason: reason.into(),
        }
    }
}

/// 要落盘的证据（调用方写入证据库后把 id 回填进 `verdict.evidence_refs`）。
#[derive(Debug, Clone, PartialEq)]
pub struct EvidenceDraft {
    /// `tool_output` / `artifact` / `test`。
    pub kind: String,
    pub bytes: Vec<u8>,
    pub mime: Option<String>,
    pub meta: Value,
}

/// 评估结果。
#[derive(Debug, Clone)]
pub struct EvaluationOutcome {
    pub verdict: Verdict,
    pub evidence: Option<EvidenceDraft>,
    pub stats: Option<CallStats>,
}

/// 评估所需的上下文。
pub struct EvalContext {
    pub criterion_id: String,
    /// 验收判据的可读描述（节点标题 + 验收要点）；judge 据此判定，而非仅看编号。
    pub criterion_detail: String,
    pub tools: Arc<ToolRegistry>,
    pub tool_ctx: ToolContext,
    /// judge/审阅用运行时（`None` → judge 不可用）。
    pub runtime: Option<Arc<ModelRuntime>>,
    /// 本次运行已有的证据 id（judge 只能引用这些）。
    pub existing_evidence: Vec<String>,
    /// 证据 id → 正文（`judge.send_evidence_body` 开时由调用方填入；judge 才能真的“看证据”）。
    pub evidence_bodies: Vec<(String, String)>,
}

impl EvalContext {
    /// 在临时/会话目录上构造（测试与 runner 共用）。
    pub fn new(criterion_id: &str, tools: Arc<ToolRegistry>, tool_ctx: ToolContext) -> Self {
        Self {
            criterion_id: criterion_id.to_string(),
            criterion_detail: criterion_id.to_string(),
            tools,
            tool_ctx,
            runtime: None,
            existing_evidence: Vec::new(),
            evidence_bodies: Vec::new(),
        }
    }

    /// 设置验收判据描述（0.1.1：让 judge 看到具体标准，而非只有 T2 这样的编号）。
    pub fn with_criterion_detail(mut self, detail: impl Into<String>) -> Self {
        self.criterion_detail = detail.into();
        self
    }

    pub fn with_runtime(mut self, runtime: Arc<ModelRuntime>) -> Self {
        self.runtime = Some(runtime);
        self
    }

    pub fn with_evidence(mut self, evidence: Vec<String>) -> Self {
        self.existing_evidence = evidence;
        self
    }

    /// 附带证据正文（仅当设置 `judge.send_evidence_body=true` 时传）。
    pub fn with_evidence_bodies(mut self, bodies: Vec<(String, String)>) -> Self {
        self.evidence_bodies = bodies;
        self
    }
}

const JUDGE_SYSTEM_PROMPT: &str = "\
你是验收判定器。基于给出的验收项与证据引用，判断是否达成，只输出 JSON：
{\"passed\": true/false, \"evidence_refs\": [\"只允许引用给定的证据 id\"], \"reason\": \"一句话理由\"}
规则：
1. `evidence_refs` 只能从「可用证据 id」里选，不能编造；没有证据时必须 passed=false。
2. 证据不足以判断时 passed=false，并在 reason 里说明缺什么。
3. 只输出 JSON，不要解释。";

#[derive(Debug, Deserialize)]
struct JudgeAnswer {
    #[serde(default)]
    passed: bool,
    #[serde(default)]
    evidence_refs: Vec<String>,
    #[serde(default)]
    reason: String,
}

/// 执行一次验收评估。
pub async fn evaluate_acceptance(acceptance: &Acceptance, ctx: &EvalContext) -> EvaluationOutcome {
    match acceptance {
        Acceptance::Command {
            command,
            expect_exit,
            stdout_contains,
        } => evaluate_command(ctx, command, *expect_exit, stdout_contains.as_deref()).await,
        Acceptance::Artifact { path, min_bytes } => evaluate_artifact(ctx, path, *min_bytes).await,
        Acceptance::Deferred => EvaluationOutcome {
            verdict: Verdict::unverified(
                &ctx.criterion_id,
                VerdictSource::Deterministic,
                "deferred: 留给后续 Check 节点或人工",
            ),
            evidence: None,
            stats: None,
        },
        Acceptance::Manual { criteria } => evaluate_judge(ctx, criteria).await,
    }
}

async fn evaluate_command(
    ctx: &EvalContext,
    command: &str,
    expect_exit: i32,
    stdout_contains: Option<&str>,
) -> EvaluationOutcome {
    // 验收命令也走风险门（与模型发起的 bash/powershell 完全同一条路）。
    // 平台优先级（0.1.1）：Windows 一律 powershell，Linux/macOS 一律 bash。
    // 命令先剥掉多余 shell 包装，再按目标 shell 转换语法（&&→;、/mnt/→盘符），
    // 避免外层展开 $var、&& 在 PowerShell 非法、WSL 路径在 Windows 不存在。
    let tool_name = crate::plan::shell_for_host();
    let normalized = crate::plan::normalize_for_shell(command, tool_name);
    let outcome = ctx
        .tools
        .call(tool_name, &ctx.tool_ctx, json!({ "command": normalized }))
        .await;

    match outcome.status {
        ToolStatus::Denied => {
            return EvaluationOutcome {
                verdict: Verdict::unverified(
                    &ctx.criterion_id,
                    VerdictSource::Deterministic,
                    format!("验收命令被风险门拒绝: {}", outcome.output),
                ),
                evidence: None,
                stats: None,
            };
        }
        ToolStatus::Timeout => {
            return EvaluationOutcome {
                verdict: Verdict::unverified(
                    &ctx.criterion_id,
                    VerdictSource::Deterministic,
                    "验收命令超时",
                ),
                evidence: None,
                stats: None,
            };
        }
        ToolStatus::Cancelled => {
            return EvaluationOutcome {
                verdict: Verdict::unverified(
                    &ctx.criterion_id,
                    VerdictSource::Deterministic,
                    "验收命令被取消",
                ),
                evidence: None,
                stats: None,
            };
        }
        ToolStatus::Ok | ToolStatus::Failed => {}
    }

    let exit_code = parse_exit_code(&outcome.output);
    let stdout_matched = match stdout_contains {
        Some(needle) => outcome.output.contains(needle),
        None => true,
    };
    let passed = exit_code == Some(expect_exit) && stdout_matched;

    let reason = if passed {
        format!("命令退出码 {} 符合预期", expect_exit)
    } else {
        let base = if exit_code != Some(expect_exit) {
            format!(
                "命令退出码 {} 与期望的 {} 不符",
                exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "未知".to_string()),
                expect_exit
            )
        } else {
            format!(
                "退出码符合，但输出里没有找到期望子串 {:?}",
                stdout_contains.unwrap_or("")
            )
        };
        let excerpt: String = outcome
            .output
            .replace(['\n', '\r'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let excerpt: String = excerpt.chars().take(300).collect();
        if excerpt.is_empty() {
            base
        } else {
            format!("{base}；输出摘要：{excerpt}")
        }
    };

    let mut verdict = Verdict::deterministic(&ctx.criterion_id, passed, reason);
    // 证据引用先占位，由调用方写入证据库后回填实际 id。
    verdict.evidence_refs = Vec::new();
    let evidence = EvidenceDraft {
        kind: "test".to_string(),
        bytes: outcome.output.clone().into_bytes(),
        mime: Some("text/plain".to_string()),
        meta: json!({
            "command": normalized,
            "original_command": command,
            "expect_exit": expect_exit,
            "exit_code": exit_code,
            "stdout_contains": stdout_contains,
            "tool_status": outcome.status.as_str(),
        }),
    };
    EvaluationOutcome {
        verdict,
        evidence: Some(evidence),
        stats: None,
    }
}

/// 在 base 目录下按文件名递归找唯一匹配（限深 3 层、最多 64 个候选）。
/// 仅用于产物路径相对项目根而 workdir 更上层的兜底；多命中则放弃，不猜。
async fn find_unique_file_below(
    base: &std::path::Path,
    wanted: &std::path::Path,
) -> Option<std::path::PathBuf> {
    let name = wanted.file_name()?;
    let mut stack: Vec<(std::path::PathBuf, usize)> = vec![(base.to_path_buf(), 0usize)];
    let mut hits: Vec<std::path::PathBuf> = Vec::new();
    while let Some((dir, depth)) = stack.pop() {
        if depth > 3 || hits.len() > 64 {
            break;
        }
        let entries = tokio::fs::read_dir(&dir).await.ok()?;
        let mut entries = entries;
        while let Ok(Some(entry)) = entries.next_entry().await {
            let Ok(ft) = entry.file_type().await else {
                continue;
            };
            let p = entry.path();
            if ft.is_dir() {
                let skip = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| matches!(n, "target" | "dist" | ".git" | "node_modules"));
                if !skip {
                    stack.push((p, depth + 1));
                }
            } else if entry.file_name().as_os_str() == name {
                hits.push(p);
            }
        }
    }
    if hits.len() == 1 { hits.pop() } else { None }
}

async fn evaluate_artifact(
    ctx: &EvalContext,
    path: &str,
    min_bytes: Option<u64>,
) -> EvaluationOutcome {
    let resolved = match resolve_in_scope(&ctx.tool_ctx, path) {
        Ok(resolved) => resolved,
        Err(error) => {
            let reason = match error {
                ScopeError::Outside(_) => format!("产物路径越界: {path}"),
                ScopeError::Invalid(_) => format!("产物路径非法: {path}"),
            };
            return EvaluationOutcome {
                verdict: Verdict::unverified(
                    &ctx.criterion_id,
                    VerdictSource::Deterministic,
                    reason,
                ),
                evidence: None,
                stats: None,
            };
        }
    };

    let bytes = match tokio::fs::read(&resolved).await {
        Ok(bytes) => bytes,
        Err(error) => {
            // 0.1.1：planner 常把产物写成相对项目根（如 README.md），但 workdir 是更上层目录
            // （如 E:\github）。在 workdir 下按文件名查一次，唯一命中才采用，避免猜错文件。
            match find_unique_file_below(&ctx.tool_ctx.workdir, &resolved).await {
                Some(found) => match tokio::fs::read(&found).await {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        return EvaluationOutcome {
                            verdict: Verdict::deterministic(
                                &ctx.criterion_id,
                                false,
                                format!("产物不存在或读不到: {path}（{error}）"),
                            ),
                            evidence: None,
                            stats: None,
                        };
                    }
                },
                None => {
                    return EvaluationOutcome {
                        verdict: Verdict::deterministic(
                            &ctx.criterion_id,
                            false,
                            format!("产物不存在或读不到: {path}（{error}）"),
                        ),
                        evidence: None,
                        stats: None,
                    };
                }
            }
        }
    };

    let len = bytes.len() as u64;
    let passed = min_bytes.map(|min| len >= min).unwrap_or(true);
    let reason = if passed {
        format!("产物存在（{len} 字节）")
    } else {
        format!(
            "产物只有 {len} 字节，小于要求的 {} 字节",
            min_bytes.unwrap_or(0)
        )
    };

    let (stored, truncated) = if bytes.len() > MAX_EVIDENCE_BYTES {
        (bytes[..MAX_EVIDENCE_BYTES].to_vec(), true)
    } else {
        (bytes, false)
    };

    EvaluationOutcome {
        verdict: Verdict::deterministic(&ctx.criterion_id, passed, reason),
        evidence: Some(EvidenceDraft {
            kind: "artifact".to_string(),
            bytes: stored,
            mime: None,
            meta: json!({ "path": path, "bytes": len, "truncated": truncated }),
        }),
        stats: None,
    }
}

async fn evaluate_judge(ctx: &EvalContext, criteria: &str) -> EvaluationOutcome {
    let Some(runtime) = &ctx.runtime else {
        return EvaluationOutcome {
            verdict: Verdict::unverified(
                &ctx.criterion_id,
                VerdictSource::Judge,
                "judge_unavailable: 没有可用的模型运行时",
            ),
            evidence: None,
            stats: None,
        };
    };
    // judge 必须显式绑定：辅助角色不能靠 executor 兜底来「充当判官」。
    if !runtime.has_role(Role::Judge) {
        return EvaluationOutcome {
            verdict: Verdict::unverified(
                &ctx.criterion_id,
                VerdictSource::Judge,
                "judge_unavailable: 未绑定 judge 角色",
            ),
            evidence: None,
            stats: None,
        };
    }

    // 0.1.1：无可用证据时保守标 unverified，不调用 judge（避免模型编造引用或误判通过）。
    // 这样节点走 Deferred 语义，而不是计入 2 次失败后把整个 run 判 failed。
    if ctx.existing_evidence.is_empty() {
        return EvaluationOutcome {
            verdict: Verdict::unverified(
                &ctx.criterion_id,
                VerdictSource::Judge,
                "judge_unavailable: 本次运行没有可用证据，保守标记为未验证（需先落证据或改确定性验收）",
            ),
            evidence: None,
            stats: None,
        };
    }

    // 证据正文（截断、带总量预算）：没有正文时 judge 只能盲猜 id，质量会很差。
    let mut body_block = String::new();
    if !ctx.evidence_bodies.is_empty() {
        body_block.push_str("证据正文（截断）：\n");
        let mut budget = 8_000usize;
        for (id, text) in &ctx.evidence_bodies {
            if budget == 0 {
                break;
            }
            let clipped: String = text.chars().take(budget.min(2_000)).collect();
            budget = budget.saturating_sub(clipped.chars().count());
            body_block.push_str(&format!("[{id}] {}\n", clipped.trim()));
        }
    }
    let user = format!(
        "验收项编号：{}\n节点说明：{}\n明确判据（据此判定）：{}\n可用证据 id：{}\n{}\n请严格依据上面的明确判据判定是否达成。若证据不足以覆盖判据，passed=false 并说明缺什么。",
        ctx.criterion_id,
        ctx.criterion_detail,
        criteria,
        if ctx.existing_evidence.is_empty() {
            "（无）".to_string()
        } else {
            ctx.existing_evidence.join(", ")
        },
        body_block
    );

    match runtime
        .complete_json::<JudgeAnswer>(Role::Judge, JUDGE_SYSTEM_PROMPT, &user, Some(1024))
        .await
    {
        Ok((answer, meta)) => {
            let stats = CallStats::from_meta(&meta);
            let invalid_refs: Vec<&String> = answer
                .evidence_refs
                .iter()
                .filter(|reference| !ctx.existing_evidence.contains(reference))
                .collect();
            if !invalid_refs.is_empty() {
                let mut verdict = Verdict::deterministic(
                    &ctx.criterion_id,
                    false,
                    format!("judge 引用了不存在的证据: {invalid_refs:?}"),
                );
                verdict.source = VerdictSource::Judge;
                return EvaluationOutcome {
                    verdict,
                    evidence: None,
                    stats: Some(stats),
                };
            }
            if answer.passed && answer.evidence_refs.is_empty() {
                let mut verdict = Verdict::deterministic(
                    &ctx.criterion_id,
                    false,
                    "judge 声称通过但没有给出证据引用",
                );
                verdict.source = VerdictSource::Judge;
                return EvaluationOutcome {
                    verdict,
                    evidence: None,
                    stats: Some(stats),
                };
            }
            let mut verdict = Verdict::deterministic(
                &ctx.criterion_id,
                answer.passed,
                if answer.reason.trim().is_empty() {
                    if answer.passed {
                        "judge 判定通过".to_string()
                    } else {
                        "judge 判定未通过".to_string()
                    }
                } else {
                    answer.reason.clone()
                },
            );
            verdict.source = VerdictSource::Judge;
            verdict.evidence_refs = answer.evidence_refs.clone();
            EvaluationOutcome {
                verdict,
                evidence: None,
                stats: Some(stats),
            }
        }
        Err(error) => EvaluationOutcome {
            verdict: Verdict::unverified(
                &ctx.criterion_id,
                VerdictSource::Judge,
                format!("judge_unavailable: {}", error.summary()),
            ),
            evidence: None,
            stats: None,
        },
    }
}

/// 从工具输出里抽 `[exit code: N]`。
pub fn parse_exit_code(output: &str) -> Option<i32> {
    let marker = "[exit code: ";
    let start = output.rfind(marker)?;
    let rest = &output[start + marker.len()..];
    let end = rest.find(']')?;
    rest[..end].trim().parse::<i32>().ok()
}

// ---------------------------------------------------------------------------
// goal 级评估（0.3.2）：确定性优先，否则 judge 判定目标是否真正达成并给出 gaps
// ---------------------------------------------------------------------------

/// goal 级评估结果（写 `goal.outcome` 事件 / 驱动增量重规划）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalVerdict {
    pub met: bool,
    /// `deterministic` / `judge`。
    pub source: String,
    pub reason: String,
    /// 未达成 / 未验证的方向（重规划输入）。
    pub gaps: Vec<String>,
    pub evidence_refs: Vec<String>,
}

/// goal 级评估输入（打包参数，避免超长参数列表）。
pub struct GoalEvalContext<'a> {
    pub goal: &'a str,
    pub plan: &'a Plan,
    pub statuses: &'a HashMap<String, NodeStatus>,
    pub verdicts: &'a HashMap<String, String>,
    pub criteria: &'a [String],
    pub existing_evidence: &'a [String],
    pub uncovered_assets: &'a [String],
    pub findings: &'a [String],
    pub runtime: Option<&'a Arc<ModelRuntime>>,
    /// 是否允许调用 judge（`planning.goal_eval_enabled` 且存在重规划额度）。
    pub allow_judge: bool,
}

fn verdict_reason(verdicts: &HashMap<String, String>, key: &str) -> String {
    verdicts
        .get(key)
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|value| {
            value
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|reason| !reason.trim().is_empty())
        .unwrap_or_else(|| "无验收原因".to_string())
}

/// 确定性 goal 评估：所有有效节点终态、至少一个 Done、无 Failed → met；否则列出 gaps。
///
/// `Skipped` / `Superseded` 视为无需完成；存在 Failed 或未完成节点一律未达成。
pub fn deterministic_goal_verdict(
    plan: &Plan,
    statuses: &HashMap<String, NodeStatus>,
    verdicts: &HashMap<String, String>,
) -> GoalVerdict {
    let status_of = |key: &str| {
        statuses
            .get(key)
            .copied()
            .unwrap_or(NodeStatus::Pending)
    };
    let mut gaps: Vec<String> = Vec::new();
    let mut has_done = false;
    let mut done_count = 0usize;
    for node in &plan.nodes {
        match status_of(&node.node_key) {
            NodeStatus::Done => {
                has_done = true;
                done_count += 1;
            }
            NodeStatus::Skipped | NodeStatus::Superseded => {}
            NodeStatus::Failed => gaps.push(format!(
                "节点 {}（{}）失败：{}",
                node.node_key,
                node.title,
                verdict_reason(verdicts, &node.node_key)
            )),
            status => gaps.push(format!(
                "节点 {}（{}）未完成（{}）",
                node.node_key,
                node.title,
                status.as_str()
            )),
        }
    }
    if gaps.is_empty() && !has_done {
        gaps.push("没有任何计划节点完成".to_string());
    }
    let met = gaps.is_empty() && has_done;
    let reason = if met {
        format!("全部有效计划节点已完成且无失败（{done_count} 个完成）")
    } else {
        format!("目标未达成：{} 项待解决", gaps.len())
    };
    GoalVerdict {
        met,
        source: "deterministic".to_string(),
        reason,
        gaps,
        evidence_refs: Vec::new(),
    }
}

const GOAL_JUDGE_SYSTEM_PROMPT: &str = "\
你是目标达成判定器（goal evaluator）。基于目标、验收判据、计划节点结果与证据，判断整个目标是否真正达成，并列出未达成/未验证的方向，只输出 JSON：
{\"met\": true/false, \"gaps\": [\"未达成或未验证的具体方向\"], \"evidence_refs\": [\"只允许引用给定的证据 id\"], \"reason\": \"一句话理由\"}
规则：
1. 只有节点结果与证据足以证明目标真正达成时才 met=true；存在失败节点或关键方向未验证时 met=false。
2. `evidence_refs` 只能从「可用证据 id」里选，不能编造；met=true 时必须给出至少一个有效证据引用。
3. met=false 时必须给出可执行的重规划方向 gaps（每条一句话，聚焦缺什么 / 下一步验证什么），不要重复已完成的工作。
4. 只输出 JSON，不要解释。";

#[derive(Debug, Deserialize)]
struct GoalJudgeAnswer {
    #[serde(default)]
    met: bool,
    #[serde(default)]
    gaps: Vec<String>,
    #[serde(default)]
    evidence_refs: Vec<String>,
    #[serde(default)]
    reason: String,
}

/// 执行 goal 级评估：确定性优先；未达成且允许时调用 judge 判断目标是否真正达成。
///
/// judge 的 `evidence_refs` 必须全部在本次运行证据表里；声称达成却无证据引用 / 编造引用
/// 时退回确定性结论。judge 不可用或调用失败时也退回确定性结论。
pub async fn evaluate_goal(ctx: &GoalEvalContext<'_>) -> (GoalVerdict, Option<CallStats>) {
    let deterministic = deterministic_goal_verdict(ctx.plan, ctx.statuses, ctx.verdicts);
    if deterministic.met || !ctx.allow_judge {
        return (deterministic, None);
    }
    let Some(runtime) = ctx.runtime else {
        return (deterministic, None);
    };
    if !runtime.has_role(Role::Judge) {
        return (deterministic, None);
    }

    let mut nodes_text = String::new();
    for node in &ctx.plan.nodes {
        let status = ctx
            .statuses
            .get(&node.node_key)
            .copied()
            .unwrap_or(NodeStatus::Pending);
        let reason = verdict_reason(ctx.verdicts, &node.node_key);
        let intent = node
            .intent
            .as_ref()
            .map(|intent| format!("；意图：{}", intent.summary()))
            .unwrap_or_default();
        nodes_text.push_str(&format!(
            "- {} [{}] {} — 状态：{}{}；验收原因：{}\n",
            node.node_key,
            node.kind.as_str(),
            node.title,
            status.as_str(),
            intent,
            reason
        ));
    }
    let list = |items: &[String], empty: &str| {
        if items.is_empty() {
            empty.to_string()
        } else {
            items.join("\n")
        }
    };
    let user = format!(
        "目标：{}\n\n目标级验收判据：\n{}\n\n计划节点与结果：\n{}\n可用证据 id：{}\n\n未覆盖资产：\n{}\n\n既有发现：\n{}\n\n请判定目标是否真正达成，并列出未达成 / 未验证的 gaps。",
        ctx.goal,
        list(ctx.criteria, "（无）"),
        nodes_text.trim_end(),
        if ctx.existing_evidence.is_empty() {
            "（无）".to_string()
        } else {
            ctx.existing_evidence.join(", ")
        },
        list(ctx.uncovered_assets, "（无）"),
        list(ctx.findings, "（无）"),
    );

    match runtime
        .complete_json::<GoalJudgeAnswer>(
            Role::Judge,
            GOAL_JUDGE_SYSTEM_PROMPT,
            &user,
            Some(1024),
        )
        .await
    {
        Ok((answer, meta)) => {
            let stats = CallStats::from_meta(&meta);
            let invalid_refs: Vec<&String> = answer
                .evidence_refs
                .iter()
                .filter(|reference| !ctx.existing_evidence.contains(reference))
                .collect();
            if !invalid_refs.is_empty() {
                let mut verdict = deterministic;
                verdict.reason = format!(
                    "goal judge 引用了不存在的证据: {invalid_refs:?}；{}",
                    verdict.reason
                );
                return (verdict, Some(stats));
            }
            if answer.met && answer.evidence_refs.is_empty() {
                let mut verdict = deterministic;
                verdict.reason = format!(
                    "goal judge 声称目标达成但没有给出证据引用；{}",
                    verdict.reason
                );
                return (verdict, Some(stats));
            }
            let mut gaps: Vec<String> = Vec::new();
            for gap in &answer.gaps {
                let gap: String = gap.trim().chars().take(300).collect();
                if !gap.is_empty() && !gaps.contains(&gap) {
                    gaps.push(gap);
                }
            }
            if !answer.met && gaps.is_empty() {
                gaps = deterministic.gaps.clone();
            }
            let reason = if answer.reason.trim().is_empty() {
                if answer.met {
                    "goal judge 判定目标达成".to_string()
                } else {
                    "goal judge 判定目标未达成".to_string()
                }
            } else {
                answer.reason.trim().to_string()
            };
            (
                GoalVerdict {
                    met: answer.met,
                    source: "judge".to_string(),
                    reason,
                    gaps: if answer.met { Vec::new() } else { gaps },
                    evidence_refs: answer.evidence_refs.clone(),
                },
                Some(stats),
            )
        }
        Err(error) => {
            let mut verdict = deterministic;
            verdict.reason = format!(
                "goal judge 不可用（{}）；{}",
                error.summary(),
                verdict.reason
            );
            (verdict, None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use wc_core::profile::{Caps, ModelProfile, Protocol};
    use wc_core::roles::RoleBinding;
    use wc_llm::{FakeProvider, FakeReply, ProfileHandle};
    use wc_tools::RiskLevel;

    fn tools(ceiling: RiskLevel) -> Arc<ToolRegistry> {
        Arc::new(ToolRegistry::builtin_with_ceiling(ceiling))
    }

    fn temp_ctx() -> (tempfile::TempDir, ToolContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ctx = ToolContext::new(&root).with_timeout(Duration::from_secs(20));
        (dir, ctx)
    }

    fn runner_with_judge(replies: Vec<FakeReply>, bind_judge: bool) -> Arc<ModelRuntime> {
        let provider = Arc::new(FakeProvider::new("judge-model", replies));
        let profile = ModelProfile {
            id: 1,
            name: "judge".into(),
            protocol: Protocol::OpenAi,
            preset: None,
            base_url: "https://api.example.com/v1".into(),
            model: "judge-model".into(),
            api_key_env: None,
            has_key: true,
            context_window: Some(128_000),
            model_max_context: Some(128_000),
            max_output: None,
            temperature: None,
            thinking: None,
            params: serde_json::json!({}),
            timeouts: None,
            concurrency: None,
            caps: Caps::default(),
            enabled: true,
        };
        let bindings = if bind_judge {
            vec![RoleBinding {
                role: Role::Judge,
                profile: "judge".into(),
                temperature: Some(0.0),
                max_output: None,
                thinking: None,
                fallbacks: vec![],
            }]
        } else {
            vec![]
        };
        Arc::new(ModelRuntime::new(
            vec![ProfileHandle::new(profile, provider)],
            bindings,
            Some("judge".into()),
        ))
    }

    #[tokio::test]
    async fn wrapped_command_acceptance_is_unwrapped_and_passes() {
        let (_dir, tool_ctx) = temp_ctx();
        let ctx = EvalContext::new("C1", tools(RiskLevel::Medium), tool_ctx);
        let command = if cfg!(windows) {
            "powershell -NoProfile -Command \"Write-Output 'wrapped-ok'\"".to_string()
        } else {
            "bash -c 'echo wrapped-ok'".to_string()
        };
        let acceptance = Acceptance::Command {
            command: command.clone(),
            expect_exit: 0,
            stdout_contains: Some("wrapped-ok".into()),
        };
        let outcome = evaluate_acceptance(&acceptance, &ctx).await;
        assert!(outcome.verdict.passed, "{}", outcome.verdict.reason);
        let evidence = outcome.evidence.expect("应产出证据");
        assert_eq!(evidence.meta["original_command"], command.as_str());
    }

    #[tokio::test]
    async fn command_acceptance_passes_and_records_evidence() {
        let (_dir, tool_ctx) = temp_ctx();
        let ctx = EvalContext::new("C1", tools(RiskLevel::Medium), tool_ctx);
        let acceptance = if cfg!(windows) {
            Acceptance::Command {
                command: "Write-Output 'ok-200'".into(),
                expect_exit: 0,
                stdout_contains: Some("ok-200".into()),
            }
        } else {
            Acceptance::Command {
                command: "echo ok-200".into(),
                expect_exit: 0,
                stdout_contains: Some("ok-200".into()),
            }
        };
        let outcome = evaluate_acceptance(&acceptance, &ctx).await;
        assert!(outcome.verdict.passed, "{}", outcome.verdict.reason);
        assert!(outcome.verdict.verified);
        assert_eq!(outcome.verdict.source, VerdictSource::Deterministic);
        let evidence = outcome.evidence.expect("命令验收应产出证据");
        assert_eq!(evidence.kind, "test");
        assert_eq!(evidence.meta["exit_code"], 0);
        assert!(String::from_utf8_lossy(&evidence.bytes).contains("ok-200"));
    }

    #[tokio::test]
    async fn command_acceptance_fails_on_wrong_exit_code_or_missing_stdout() {
        let (_dir, tool_ctx) = temp_ctx();
        let ctx = EvalContext::new("C1", tools(RiskLevel::Medium), tool_ctx);

        let failing = Acceptance::Command {
            command: "exit 3".into(),
            expect_exit: 0,
            stdout_contains: None,
        };
        let outcome = evaluate_acceptance(&failing, &ctx).await;
        assert!(!outcome.verdict.passed);
        assert!(
            outcome.verdict.reason.contains("退出码"),
            "{}",
            outcome.verdict.reason
        );

        let missing_stdout = Acceptance::Command {
            command: if cfg!(windows) {
                "Write-Output 'nope'".into()
            } else {
                "echo nope".into()
            },
            expect_exit: 0,
            stdout_contains: Some("expected-token".into()),
        };
        let outcome = evaluate_acceptance(&missing_stdout, &ctx).await;
        assert!(!outcome.verdict.passed);
        assert!(
            outcome.verdict.reason.contains("子串"),
            "{}",
            outcome.verdict.reason
        );
    }

    #[tokio::test]
    async fn command_acceptance_is_denied_by_risk_ceiling() {
        let (_dir, tool_ctx) = temp_ctx();
        // 风险上限 low → bash/powershell(medium) 被拒
        let ctx = EvalContext::new("C1", tools(RiskLevel::Low), tool_ctx);
        let acceptance = Acceptance::Command {
            command: "echo hi".into(),
            expect_exit: 0,
            stdout_contains: None,
        };
        let outcome = evaluate_acceptance(&acceptance, &ctx).await;
        assert!(!outcome.verdict.passed);
        assert!(!outcome.verdict.verified, "被拒的验收不算已判定");
        assert!(
            outcome.verdict.reason.contains("风险门"),
            "{}",
            outcome.verdict.reason
        );
        assert!(outcome.evidence.is_none());
    }

    #[tokio::test]
    async fn artifact_acceptance_checks_existence_and_min_bytes() {
        let (_dir, tool_ctx) = temp_ctx();
        std::fs::write(tool_ctx.workdir.join("dist.txt"), "0123456789").unwrap();
        let ctx = EvalContext::new("C2", tools(RiskLevel::Medium), tool_ctx.clone());

        let ok = evaluate_acceptance(
            &Acceptance::Artifact {
                path: "dist.txt".into(),
                min_bytes: Some(5),
            },
            &ctx,
        )
        .await;
        assert!(ok.verdict.passed, "{}", ok.verdict.reason);
        let evidence = ok.evidence.unwrap();
        assert_eq!(evidence.kind, "artifact");
        assert_eq!(evidence.bytes.len(), 10);
        assert_eq!(evidence.meta["bytes"], 10);

        let too_small = evaluate_acceptance(
            &Acceptance::Artifact {
                path: "dist.txt".into(),
                min_bytes: Some(100),
            },
            &ctx,
        )
        .await;
        assert!(!too_small.verdict.passed);
        assert!(
            too_small.verdict.reason.contains("小于要求"),
            "{}",
            too_small.verdict.reason
        );

        let missing = evaluate_acceptance(
            &Acceptance::Artifact {
                path: "nope.bin".into(),
                min_bytes: None,
            },
            &ctx,
        )
        .await;
        assert!(!missing.verdict.passed);
        assert!(missing.verdict.reason.contains("产物不存在"));
        assert!(missing.evidence.is_none());
    }

    #[tokio::test]
    async fn artifact_outside_scope_is_unverified() {
        let (_dir, tool_ctx) = temp_ctx();
        let ctx = EvalContext::new("C2", tools(RiskLevel::Medium), tool_ctx);
        let outcome = evaluate_acceptance(
            &Acceptance::Artifact {
                path: "../../etc/passwd".into(),
                min_bytes: None,
            },
            &ctx,
        )
        .await;
        assert!(!outcome.verdict.passed);
        assert!(!outcome.verdict.verified);
        assert!(
            outcome.verdict.reason.contains("越界"),
            "{}",
            outcome.verdict.reason
        );
    }

    #[tokio::test]
    async fn judge_passes_only_with_valid_evidence_refs() {
        let (_dir, tool_ctx) = temp_ctx();
        let runtime = runner_with_judge(
            vec![FakeReply::text(
                r#"{"passed":true,"evidence_refs":["ev_1"],"reason":"证据显示功能已实现"}"#,
            )],
            true,
        );
        let ctx = EvalContext::new("C3", tools(RiskLevel::Medium), tool_ctx)
            .with_runtime(runtime)
            .with_evidence(vec!["ev_1".to_string()]);

        let outcome = evaluate_acceptance(
            &Acceptance::Manual {
                criteria: "报告包含端口清单且不少于200字节".into(),
            },
            &ctx,
        )
        .await;
        assert!(outcome.verdict.passed, "{}", outcome.verdict.reason);
        assert_eq!(outcome.verdict.source, VerdictSource::Judge);
        assert_eq!(outcome.verdict.evidence_refs, vec!["ev_1".to_string()]);
        assert!(outcome.stats.is_some(), "judge 调用应计入用量");
    }

    #[tokio::test]
    async fn judge_with_invented_evidence_ref_cannot_pass() {
        let (_dir, tool_ctx) = temp_ctx();
        let runtime = runner_with_judge(
            vec![FakeReply::text(
                r#"{"passed":true,"evidence_refs":["ev_fake"],"reason":"我觉得可以"}"#,
            )],
            true,
        );
        let ctx = EvalContext::new("C3", tools(RiskLevel::Medium), tool_ctx)
            .with_runtime(runtime)
            .with_evidence(vec!["ev_1".to_string()]);
        let outcome = evaluate_acceptance(
            &Acceptance::Manual {
                criteria: "报告包含端口清单且不少于200字节".into(),
            },
            &ctx,
        )
        .await;
        assert!(!outcome.verdict.passed, "引用不存在的证据必须判不通过");
        assert!(
            outcome.verdict.reason.contains("不存在的证据"),
            "{}",
            outcome.verdict.reason
        );
    }

    #[tokio::test]
    async fn judge_claiming_pass_without_refs_is_rejected() {
        let (_dir, tool_ctx) = temp_ctx();
        let runtime = runner_with_judge(
            vec![FakeReply::text(
                r#"{"passed":true,"evidence_refs":[],"reason":"看着不错"}"#,
            )],
            true,
        );
        let ctx = EvalContext::new("C3", tools(RiskLevel::Medium), tool_ctx)
            .with_runtime(runtime)
            .with_evidence(vec!["ev_1".to_string()]);
        let outcome = evaluate_acceptance(
            &Acceptance::Manual {
                criteria: "报告包含端口清单且不少于200字节".into(),
            },
            &ctx,
        )
        .await;
        assert!(!outcome.verdict.passed);
        assert!(
            outcome.verdict.reason.contains("没有给出证据引用"),
            "{}",
            outcome.verdict.reason
        );
    }

    #[tokio::test]
    async fn unbound_judge_role_falls_back_to_active_profile() {
        let (_dir, tool_ctx) = temp_ctx();
        let runtime = runner_with_judge(
            vec![FakeReply::text(
                r#"{"passed":true,"evidence_refs":["ev_1"],"reason":"兑底模型验收通过"}"#,
            )],
            false,
        );
        let ctx = EvalContext::new("C3", tools(RiskLevel::Medium), tool_ctx)
            .with_runtime(runtime)
            .with_evidence(vec!["ev_1".to_string()]);
        let outcome = evaluate_acceptance(
            &Acceptance::Manual {
                criteria: "报告包含端口清单且不少于200字节".into(),
            },
            &ctx,
        )
        .await;
        assert!(outcome.verdict.passed, "{}", outcome.verdict.reason);
        assert!(outcome.verdict.verified);
        assert!(
            outcome
                .stats
                .as_ref()
                .is_some_and(|stats| stats.role == Role::Judge),
            "judge 调用应返回用量统计（用于用量页角色明细）"
        );
    }

    #[tokio::test]
    async fn judge_failure_stays_unverified() {
        let (_dir, tool_ctx) = temp_ctx();
        let runtime = runner_with_judge(vec![], false);
        let ctx = EvalContext::new("C3", tools(RiskLevel::Medium), tool_ctx)
            .with_runtime(runtime)
            .with_evidence(vec!["ev_1".to_string()]);
        let outcome = evaluate_acceptance(
            &Acceptance::Manual {
                criteria: "报告包含端口清单且不少于200字节".into(),
            },
            &ctx,
        )
        .await;
        assert!(!outcome.verdict.passed);
        assert!(!outcome.verdict.verified, "judge 调用失败应保持未验证");
        assert!(
            outcome.verdict.reason.contains("judge_unavailable"),
            "{}",
            outcome.verdict.reason
        );
    }

    #[tokio::test]
    async fn judge_without_evidence_is_conservatively_unverified() {
        let (_dir, tool_ctx) = temp_ctx();
        let runtime = runner_with_judge(vec![], true);
        let ctx = EvalContext::new("C3", tools(RiskLevel::Medium), tool_ctx).with_runtime(runtime);
        let outcome = evaluate_acceptance(
            &Acceptance::Manual {
                criteria: "报告包含端口清单且不少于200字节".into(),
            },
            &ctx,
        )
        .await;
        assert!(!outcome.verdict.passed);
        assert!(
            !outcome.verdict.verified,
            "无证据必须保守标未验证，不计入失败重试"
        );
        assert!(outcome.verdict.reason.contains("没有可用证据"));
        assert!(outcome.stats.is_none(), "无证据不应消耗模型调用");
    }

    #[tokio::test]
    async fn missing_runtime_leaves_manual_unverified() {
        let (_dir, tool_ctx) = temp_ctx();
        let ctx = EvalContext::new("C3", tools(RiskLevel::Medium), tool_ctx);
        let outcome = evaluate_acceptance(
            &Acceptance::Manual {
                criteria: "报告包含端口清单且不少于200字节".into(),
            },
            &ctx,
        )
        .await;
        assert!(!outcome.verdict.verified);
        assert!(outcome.verdict.reason.contains("judge_unavailable"));
    }

    #[tokio::test]
    async fn deferred_acceptance_never_self_certifies() {
        let (_dir, tool_ctx) = temp_ctx();
        let ctx = EvalContext::new("C4", tools(RiskLevel::Medium), tool_ctx);
        let outcome = evaluate_acceptance(&Acceptance::Deferred, &ctx).await;
        assert!(!outcome.verdict.passed);
        assert!(!outcome.verdict.verified);
        assert!(outcome.evidence.is_none());
    }

    #[test]
    fn exit_code_parsing_takes_the_last_marker() {
        assert_eq!(parse_exit_code("boom\n[exit code: 12]"), Some(12));
        assert_eq!(parse_exit_code("[exit code: 0]\n[exit code: 3]"), Some(3));
        assert_eq!(parse_exit_code("no marker"), None);
        assert_eq!(parse_exit_code("[exit code: abc]"), None);
    }

    #[tokio::test]
    async fn judge_receives_evidence_body_when_provided() {
        let provider = Arc::new(FakeProvider::new(
            "judge-model",
            vec![FakeReply::text(
                r#"{"passed":true,"evidence_refs":["ev_1"],"reason":"证据正文显示已实现"}"#,
            )],
        ));
        let profile = ModelProfile {
            id: 1,
            name: "judge".into(),
            protocol: Protocol::OpenAi,
            preset: None,
            base_url: "https://api.example.com/v1".into(),
            model: "judge-model".into(),
            api_key_env: None,
            has_key: true,
            context_window: Some(128_000),
            model_max_context: Some(128_000),
            max_output: None,
            temperature: None,
            thinking: None,
            params: serde_json::json!({}),
            timeouts: None,
            concurrency: None,
            caps: Caps::default(),
            enabled: true,
        };
        let runtime = Arc::new(ModelRuntime::new(
            vec![ProfileHandle::new(profile, provider.clone())],
            vec![RoleBinding {
                role: Role::Judge,
                profile: "judge".into(),
                temperature: None,
                max_output: None,
                thinking: None,
                fallbacks: vec![],
            }],
            Some("judge".into()),
        ));
        let (_dir, tool_ctx) = temp_ctx();
        let ctx = EvalContext::new("C3", tools(RiskLevel::Medium), tool_ctx)
            .with_runtime(runtime)
            .with_evidence(vec!["ev_1".into()])
            .with_evidence_bodies(vec![("ev_1".into(), "测试输出：全部 12 个用例通过".into())]);
        let outcome = evaluate_acceptance(
            &Acceptance::Manual {
                criteria: "报告包含端口清单且不少于200字节".into(),
            },
            &ctx,
        )
        .await;
        assert!(outcome.verdict.passed, "{}", outcome.verdict.reason);
        let calls = provider.calls();
        let user = calls[0]
            .messages
            .iter()
            .find(|msg| msg.role == wc_llm::Role::User)
            .unwrap();
        assert!(
            user.content.contains("全部 12 个用例通过"),
            "judge 应看到证据正文: {}",
            user.content
        );
        assert!(user.content.contains("[ev_1]"));
    }

    fn goal_plan() -> Plan {
        Plan {
            objective: "验证目标".into(),
            analysis: None,
            nodes: vec![
                crate::plan::PlanNode {
                    node_key: "T1".into(),
                    title: "准备".into(),
                    kind: crate::plan::NodeKind::Work,
                    depends_on: vec![],
                    tool_hint: None,
                    acceptance: Some(Acceptance::Manual {
                        criteria: "完成准备并产出不少于10字节的记录".into(),
                    }),
                    intent: None,
                    asset_ids: vec![],
                },
                crate::plan::PlanNode {
                    node_key: "C1".into(),
                    title: "验收".into(),
                    kind: crate::plan::NodeKind::Check,
                    depends_on: vec!["T1".into()],
                    tool_hint: None,
                    acceptance: Some(Acceptance::Command {
                        command: "echo ok".into(),
                        expect_exit: 0,
                        stdout_contains: None,
                    }),
                    intent: None,
                    asset_ids: vec![],
                },
            ],
        }
    }

    #[test]
    fn deterministic_goal_verdict_marks_met_and_lists_gaps() {
        let plan = goal_plan();
        let mut statuses = HashMap::new();
        statuses.insert("T1".into(), NodeStatus::Done);
        statuses.insert("C1".into(), NodeStatus::Done);
        let verdict = deterministic_goal_verdict(&plan, &statuses, &HashMap::new());
        assert!(verdict.met);
        assert_eq!(verdict.source, "deterministic");
        assert!(verdict.gaps.is_empty());

        statuses.insert("C1".into(), NodeStatus::Failed);
        let mut verdicts = HashMap::new();
        verdicts.insert(
            "C1".into(),
            r#"{"passed":false,"reason":"退出码不符"}"#.into(),
        );
        let verdict = deterministic_goal_verdict(&plan, &statuses, &verdicts);
        assert!(!verdict.met);
        assert_eq!(verdict.gaps.len(), 1);
        assert!(
            verdict.gaps[0].contains("C1") && verdict.gaps[0].contains("退出码不符"),
            "{:?}",
            verdict.gaps
        );

        let mut pending = HashMap::new();
        pending.insert("T1".into(), NodeStatus::Done);
        let verdict = deterministic_goal_verdict(&plan, &pending, &HashMap::new());
        assert!(!verdict.met);
        assert!(
            verdict.gaps[0].contains("C1") && verdict.gaps[0].contains("未完成"),
            "{:?}",
            verdict.gaps
        );
    }

    #[tokio::test]
    async fn goal_judge_confirms_met_with_valid_evidence_and_rejects_invented_refs() {
        let plan = goal_plan();
        let mut statuses = HashMap::new();
        statuses.insert("T1".into(), NodeStatus::Done);
        statuses.insert("C1".into(), NodeStatus::Failed);
        let mut verdicts = HashMap::new();
        verdicts.insert(
            "C1".into(),
            r#"{"passed":false,"reason":"命令失败"}"#.into(),
        );
        let evidence = vec!["ev_1".to_string()];
        let criteria = vec!["目标：验证目标".to_string()];

        let runtime = runner_with_judge(
            vec![FakeReply::text(
                r#"{"met":true,"gaps":[],"evidence_refs":["ev_1"],"reason":"目标已由其它证据证明"}"#,
            )],
            true,
        );
        let (verdict, stats) = evaluate_goal(&GoalEvalContext {
            goal: "验证目标",
            plan: &plan,
            statuses: &statuses,
            verdicts: &verdicts,
            criteria: &criteria,
            existing_evidence: &evidence,
            uncovered_assets: &[],
            findings: &[],
            runtime: Some(&runtime),
            allow_judge: true,
        })
        .await;
        assert!(verdict.met, "{}", verdict.reason);
        assert_eq!(verdict.source, "judge");
        assert_eq!(verdict.evidence_refs, vec!["ev_1".to_string()]);
        assert!(stats.is_some(), "goal judge 调用应计入用量");

        let runtime = runner_with_judge(
            vec![FakeReply::text(
                r#"{"met":true,"gaps":[],"evidence_refs":["ev_fake"],"reason":"瞎编"}"#,
            )],
            true,
        );
        let (verdict, _) = evaluate_goal(&GoalEvalContext {
            goal: "验证目标",
            plan: &plan,
            statuses: &statuses,
            verdicts: &verdicts,
            criteria: &criteria,
            existing_evidence: &evidence,
            uncovered_assets: &[],
            findings: &[],
            runtime: Some(&runtime),
            allow_judge: true,
        })
        .await;
        assert!(!verdict.met, "编造证据引用不得判达成");
        assert_eq!(verdict.source, "deterministic");
        assert!(verdict.reason.contains("不存在的证据"), "{}", verdict.reason);

        let runtime = runner_with_judge(
            vec![FakeReply::text(
                r#"{"met":true,"gaps":[],"evidence_refs":["ev_1"],"reason":"不该被调用"}"#,
            )],
            true,
        );
        let (verdict, stats) = evaluate_goal(&GoalEvalContext {
            goal: "验证目标",
            plan: &plan,
            statuses: &statuses,
            verdicts: &verdicts,
            criteria: &criteria,
            existing_evidence: &evidence,
            uncovered_assets: &[],
            findings: &[],
            runtime: Some(&runtime),
            allow_judge: false,
        })
        .await;
        assert!(!verdict.met);
        assert!(stats.is_none(), "allow_judge=false 不应调用 judge");
    }
}
