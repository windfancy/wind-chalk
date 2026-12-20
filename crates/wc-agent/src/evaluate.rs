//! 验收评估（M3）：确定性验收（`Command` / `Artifact`）+ `judge` 语义判定（仅 `Manual`）。
//!
//! 规则（§4.5 / §10 M3）：
//! - **确定性优先**：`Command` / `Artifact` 走工具/文件系统执行，结果不可被 judge 推翻；
//! - judge 只在 `Manual` 上启用，且其 `evidence_refs` 必须全部能在**本次运行的证据表**里找到，
//!   任一引用无效或没有引用 → 判定按 `passed=false` 处理（「无有效证据引用不得通过」）；
//! - `Deferred` 不自证：保持未验证（等后续 Check 节点或人工）；
//! - judge 不可用（未显式绑定 `judge` 角色 / 调用失败）→ `verified=false`，不猜测。

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use wc_core::roles::Role;
use wc_llm::ModelRuntime;
use wc_tools::{ScopeError, ToolContext, ToolRegistry, ToolStatus, resolve_in_scope};

use crate::plan::Acceptance;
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
            tools,
            tool_ctx,
            runtime: None,
            existing_evidence: Vec::new(),
            evidence_bodies: Vec::new(),
        }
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
        Acceptance::Manual => evaluate_judge(ctx).await,
    }
}

async fn evaluate_command(
    ctx: &EvalContext,
    command: &str,
    expect_exit: i32,
    stdout_contains: Option<&str>,
) -> EvaluationOutcome {
    // 验收命令也走风险门（与模型发起的 bash/powershell 完全同一条路）。
    // 若 planner 把命令又包了一层 shell（powershell -Command "..." 等），先剥掉再交给平台 shell，
    // 否则外层会提前展开 $var 导致命令静默失败。
    let normalized = crate::plan::normalize_acceptance_command(command);
    let tool_name = if cfg!(windows) { "powershell" } else { "bash" };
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

async fn evaluate_judge(ctx: &EvalContext) -> EvaluationOutcome {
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
        "验收项：{}\n可用证据 id：{}\n{}\n请判定是否达成。",
        ctx.criterion_id,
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

        let outcome = evaluate_acceptance(&Acceptance::Manual, &ctx).await;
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
        let outcome = evaluate_acceptance(&Acceptance::Manual, &ctx).await;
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
        let outcome = evaluate_acceptance(&Acceptance::Manual, &ctx).await;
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
        let outcome = evaluate_acceptance(&Acceptance::Manual, &ctx).await;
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
        let outcome = evaluate_acceptance(&Acceptance::Manual, &ctx).await;
        assert!(!outcome.verdict.passed);
        assert!(!outcome.verdict.verified, "judge 调用失败应保持未验证");
        assert!(
            outcome.verdict.reason.contains("judge_unavailable"),
            "{}",
            outcome.verdict.reason
        );
    }

    #[tokio::test]
    async fn missing_runtime_leaves_manual_unverified() {
        let (_dir, tool_ctx) = temp_ctx();
        let ctx = EvalContext::new("C3", tools(RiskLevel::Medium), tool_ctx);
        let outcome = evaluate_acceptance(&Acceptance::Manual, &ctx).await;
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
        let outcome = evaluate_acceptance(&Acceptance::Manual, &ctx).await;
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
}
