//! `approver` 角色模型审批（0.3.4 / 0.3.5 自动审核闭环）：
//! - 工具调用审批：风险不超过 `approvals.model_auto_max_risk` 时，模型可自动 `allow_once`；
//!   模型拒绝 / 低置信 / 超时 / 未绑定 approver 一律回落人工挂起（不自动放行也不自动拒绝）。
//! - finding 审核：输出结构化结论 `supports / contradicts / insufficient` + 置信 + 有效证据引用。
//!   仅 `supports` 且 `evidence_refs` 非空且 ⊆ 提供的证据集时才由 approver 落 `verified`；
//!   `contradicts` / `insufficient` 保持 `unverified` 并写清晰中文备注供人工复核，不自动标误报。
//! - 证据真实性核验：按需手动触发，仅产出建议并写审计（`decided_by=model`）。

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use wc_core::roles::Role;
use wc_llm::ModelRuntime;
use wc_store::{
    EvidenceRow, FindingReview, FindingVerificationPatch, NewApprovalDecision,
    NewFindingVerification, VerificationActor,
};

use crate::api::{load_runtime, settings_map};
use crate::error::HttpError;
use crate::state::AppState;

/// 模型审批置信阈值（低于该值回落人工）。
pub const MIN_AUTO_CONFIDENCE: f64 = 0.7;
/// finding 自动审核生效阈值：达到该置信度才自动写入验证状态/拒绝备注；低于该值只记建议。
pub const AUTO_REVIEW_MIN_CONFIDENCE: f64 = 0.8;
/// finding 自动审核一次最多读取的证据条数。
const AUTO_REVIEW_MAX_EVIDENCE: usize = 8;

/// 模型审批/核验的结构化输出（同时写入 `approval_decisions.details_json`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelVerdict {
    /// `allow` / `deny`（工具审批），`accept` / `reject` / `uncertain`（核验与审核）。
    #[serde(default)]
    pub decision: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
}

impl ModelVerdict {
    pub fn decision_lower(&self) -> String {
        self.decision.trim().to_ascii_lowercase()
    }

    pub fn confidence_or_zero(&self) -> f64 {
        self.confidence.unwrap_or(0.0).clamp(0.0, 1.0)
    }
}

/// approver（工具自动审批 / 证据核验 / finding 审核）的输出预算。
/// 思考型模型的 reasoning 会占用输出预算，512 常导致正文为空 → 恒回落人工。
const APPROVER_MAX_OUTPUT: u32 = 2048;

fn risk_rank(text: &str) -> u8 {
    match text.trim().to_ascii_lowercase().as_str() {
        "none" => 0,
        "low" => 1,
        "medium" => 2,
        "high" => 3,
        "critical" => 4,
        _ => 9,
    }
}

/// 设置是否允许模型自动审批该风险档的工具调用。
pub fn auto_approve_allowed(settings: &HashMap<String, Value>, risk: &str) -> bool {
    let enabled = wc_core::settings::bool_or(
        settings.get("approvals.model_auto_enabled"),
        "approvals.model_auto_enabled",
    );
    if !enabled {
        return false;
    }
    let max_risk = settings
        .get("approvals.model_auto_max_risk")
        .and_then(Value::as_str)
        .unwrap_or("high");
    let max_rank = risk_rank(max_risk);
    max_rank > 0 && risk_rank(risk) <= max_rank
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push_str("…（已截断）");
    }
    out
}

const APPROVAL_SYSTEM: &str = "你是安全测试智能体的审批角色（approver）。\
根据工具名、风险档、调用参数与命中的规则，判断这次工具调用是否属于已授权的安全测试操作。\
只输出 JSON：{\"decision\":\"allow\" 或 \"deny\",\"reason\":\"简短中文理由\",\"confidence\":0.0~1.0,\"evidence_refs\":[]}。\
硬拒规则、目标范围之外、明显破坏性/越权/凭据窃取类操作必须 deny；不确定时 confidence 给低分。";

/// 尝试用 `approver` 角色自动审批一次工具调用；返回 `None` 表示回落人工。
pub async fn review_tool_call(
    runtime: &Arc<ModelRuntime>,
    request: &wc_tools::ApprovalRequest,
    settings: &HashMap<String, Value>,
) -> Option<wc_tools::ApprovalResolution> {
    // 强制人工边界：目标范围外、逐工具强制审批策略命中时不允许模型自动放行。
    if let Some(rule) = request.rule_hit.as_deref()
        && (rule.starts_with("target_scope") || rule.starts_with("policy:"))
    {
        return None;
    }
    if !auto_approve_allowed(settings, request.risk.as_str()) {
        return None;
    }
    // 必须显式绑定 approver，避免 executor 自批自的工具调用。
    if !runtime.is_explicitly_bound(Role::Approver) || !runtime.has_role(Role::Approver) {
        return None;
    }
    let timeout_secs = wc_core::settings::int_or(
        settings.get("approvals.model_auto_timeout_seconds"),
        "approvals.model_auto_timeout_seconds",
    )
    .clamp(5, 300) as u64;
    let args_text = truncate(&request.args.to_string(), 4_000);
    let user = format!(
        "会话：{}\n工具：{}\n风险档：{}\n命中规则：{}\n参数：{}",
        request.session_id,
        request.tool_name,
        request.risk.as_str(),
        request.rule_hit.as_deref().unwrap_or("（无）"),
        args_text
    );
    let call = runtime.complete_json::<ModelVerdict>(
        Role::Approver,
        APPROVAL_SYSTEM,
        &user,
        Some(APPROVER_MAX_OUTPUT),
    );
    let verdict = match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), call).await {
        Ok(Ok((verdict, _meta))) => verdict,
        Ok(Err(error)) => {
            tracing::warn!(%error, "approver 模型审批失败，回落人工");
            return None;
        }
        Err(_) => {
            tracing::warn!(timeout_secs, "approver 模型审批超时，回落人工");
            return None;
        }
    };
    let decision = verdict.decision_lower();
    if decision == "allow" && verdict.confidence_or_zero() >= MIN_AUTO_CONFIDENCE {
        let reason = verdict
            .reason
            .clone()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| "approver 模型判定在授权范围内".to_string());
        let details = serde_json::to_value(&verdict).ok();
        return Some(wc_tools::ApprovalResolution {
            decision: wc_tools::ApprovalDecision::AllowOnce,
            decided_by: "model".to_string(),
            reason: Some(reason),
            details,
        });
    }
    // 模型拒绝 / 低置信 → 回落人工（不自动否决，保留人工判断）。
    tracing::info!(
        decision = %decision,
        confidence = ?verdict.confidence,
        "approver 模型未给出可自动放行的结论，回落人工审批"
    );
    None
}

async fn record_verdict(
    state: &Arc<AppState>,
    session_id: &str,
    tool_name: &str,
    verdict: &ModelVerdict,
    target: Option<(&str, &str)>,
) {
    // details 保留 verdict 原字段，并附带被审核对象 id（finding_id / evidence_id），
    // 便于审批记录与复核页对账到具体 finding。
    let mut details = serde_json::to_value(verdict).ok();
    if let Some((key, id)) = target
        && let Some(details) = details.as_mut()
        && let Some(map) = details.as_object_mut()
    {
        map.insert(key.to_string(), json!(id));
    }
    let _ = state
        .store
        .insert_approval_decision(NewApprovalDecision {
            approval_id: None,
            session_id: session_id.to_string(),
            run_id: None,
            tool_name: tool_name.to_string(),
            args_hash: None,
            risk: None,
            rule_hit: None,
            decision: verdict.decision_lower(),
            decided_by: "model".to_string(),
            reason: verdict.reason.clone(),
            details_json: details.map(|value| value.to_string()),
        })
        .await;
}

/// 按头 40% + 中 20% + 尾 40% 采样长文本（保留开头上下文与最新结论，不只看开头）。
fn sample_text(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    let head = max_chars * 2 / 5;
    let mid = max_chars / 5;
    let tail = max_chars.saturating_sub(head + mid);
    let mid_start = chars.len() / 2 - mid / 2;
    let mut out: String = chars[..head].iter().collect();
    out.push_str("\n…（中间省略）…\n");
    out.extend(chars[mid_start..mid_start + mid].iter());
    out.push_str("\n…（中间省略）…\n");
    out.extend(chars[chars.len() - tail..].iter());
    out
}

/// 读取证据文件正文并按预算采样（仅文本类；头 40% + 中 20% + 尾 40%）。
fn evidence_excerpt(state: &AppState, evidence: &EvidenceRow, max_chars: usize) -> String {
    use std::io::Read;

    if evidence.path.contains("..") {
        return String::new();
    }
    let path = crate::workspaces::evidence_physical_path(evidence, &state.paths.data_dir);
    let Ok(file) = std::fs::File::open(&path) else {
        return String::new();
    };
    // 限制读取上限（按字符预算的 8 倍字节，足够覆盖多字节 UTF-8 与中段采样）。
    let byte_cap = (max_chars.saturating_mul(8)).max(16_384) as u64;
    let mut bytes = Vec::new();
    if file.take(byte_cap).read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    sample_text(&text, max_chars)
}

const EVIDENCE_SYSTEM: &str = "你是安全测试智能体的审批角色（approver），负责核验一条证据的真实性与一致性。\
检查：证据内容是否真实来自工具输出、摘要/命令与证据是否匹配、是否存在伪造或空洞占位。\
只输出 JSON：{\"decision\":\"accept\" 或 \"reject\" 或 \"uncertain\",\"reason\":\"简短中文理由\",\"confidence\":0.0~1.0,\"evidence_refs\":[\"证据 id\"]}。";

/// 让 `approver` 角色对一条证据给出真实性核验建议，并写审计。仅建议，不改验证状态。
pub async fn evaluate_evidence(
    state: &Arc<AppState>,
    session_id: &str,
    evidence: &EvidenceRow,
) -> Result<ModelVerdict, HttpError> {
    let settings = settings_map(state).await?;
    if !wc_core::settings::bool_or(
        settings.get("approvals.model_auto_evidence"),
        "approvals.model_auto_evidence",
    ) {
        return Err(HttpError::new(
            wc_core::ErrorCode::Validation,
            "未启用 `approvals.model_auto_evidence`：请在设置中开启证据核验",
        ));
    }
    let runtime = load_runtime(state, Some(session_id)).await?;
    if !runtime.is_explicitly_bound(Role::Approver) || !runtime.has_role(Role::Approver) {
        return Err(HttpError::new(
            wc_core::ErrorCode::RoleProfileMissing,
            "approver 角色未显式绑定可用模型 Profile",
        ));
    }
    let excerpt = evidence_excerpt(state, evidence, 2_000);
    let user = format!(
        "证据 id：{}\n类型：{}\nMIME：{}\n字节数：{}\nSHA256：{}\n元数据：{}\n内容节选：\n{}",
        evidence.id,
        evidence.kind,
        evidence.mime.as_deref().unwrap_or("未知"),
        evidence.bytes,
        evidence.sha256,
        truncate(evidence.meta_json.as_deref().unwrap_or(""), 600),
        if excerpt.is_empty() {
            "（无文本内容）".to_string()
        } else {
            excerpt
        }
    );
    let (verdict, _meta) = runtime
        .complete_json::<ModelVerdict>(Role::Approver, EVIDENCE_SYSTEM, &user, Some(APPROVER_MAX_OUTPUT))
        .await
        .map_err(|error| HttpError::new(wc_core::ErrorCode::Internal, error.summary()))?;
    record_verdict(
        state,
        session_id,
        "evidence_verify",
        &verdict,
        Some(("evidence_id", &evidence.id)),
    )
    .await;
    Ok(verdict)
}

const FINDING_SYSTEM: &str = "你是安全测试智能体的审批角色（approver），负责审核一条安全发现（finding）是否有证据支撑。\
你会看到 finding 内容、核验状态与该 finding 关联证据的元数据（URL/方法/命令/参数）与正文节选。\
只输出 JSON：{\"conclusion\":\"supports\" 或 \"contradicts\" 或 \"insufficient\",\"confidence\":0.0~1.0,\"evidence_refs\":[\"引用的证据 id\"],\"reason\":\"中文具体理由\"}。\
判定规则：\
- supports：证据正文/元数据确实直接支撑 finding 的关键断言（端口/服务/响应/报告等），且 evidence_refs 列出具体支撑的证据 id；\
- contradicts：证据内容与 finding 结论矛盾（例如响应显示 403 而非越权数据、端口未开放等）；\
- insufficient：没有证据、证据与断言无关、或信息不足以判断。\
没有证据时一律 insufficient；不要仅因 finding 尚无人工复核就判定 insufficient。";

/// finding 审核的结构化结论。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FindingAssessment {
    /// `supports` / `contradicts` / `insufficient`。
    #[serde(default)]
    pub conclusion: String,
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
    #[serde(default)]
    pub reason: String,
}

impl FindingAssessment {
    pub fn conclusion_lower(&self) -> String {
        self.conclusion.trim().to_ascii_lowercase()
    }

    pub fn confidence_or_zero(&self) -> f64 {
        self.confidence.unwrap_or(0.0).clamp(0.0, 1.0)
    }
}

/// finding 审核结果（含审核后的 review 状态与是否已自动落状态）。
#[derive(Debug, Clone)]
pub struct FindingReviewOutcome {
    pub assessment: FindingAssessment,
    pub review: Option<FindingReview>,
    /// 是否按结论自动写入（supports+有效引用 → verified；其余写备注）。
    pub applied: bool,
}

/// 把关联证据整理成审核提示里的证据清单（含元数据与正文采样，缺失记录明确标注）。
async fn finding_evidence_blocks(
    state: &Arc<AppState>,
    evidence_ids: &[String],
    body_chars: usize,
) -> String {
    if evidence_ids.is_empty() {
        return "（无关联证据：没有真实产出的证据支撑该 finding，conclusion 应为 insufficient）".to_string();
    }
    let mut blocks = Vec::new();
    for id in evidence_ids.iter().take(AUTO_REVIEW_MAX_EVIDENCE) {
        match state.store.get_evidence(id).await {
            Ok(Some(evidence)) => {
                let excerpt = evidence_excerpt(state, &evidence, body_chars);
                let excerpt_text = if excerpt.trim().is_empty() {
                    "（无文本内容或文件不可读）".to_string()
                } else {
                    excerpt
                };
                blocks.push(format!(
                    "- {} | kind={} | bytes={} | mime={}\n  元数据：{}\n  正文采样：\n{}",
                    evidence.id,
                    evidence.kind,
                    evidence.bytes,
                    evidence.mime.as_deref().unwrap_or("未知"),
                    truncate(evidence.meta_json.as_deref().unwrap_or("（无）"), 1200),
                    excerpt_text
                ));
            }
            Ok(None) => blocks.push(format!("- {id}（证据记录缺失）")),
            Err(error) => blocks.push(format!("- {id}（读取证据失败：{error}）")),
        }
    }
    blocks.join("\n")
}

/// 审核一条 finding：调 approver 产出结构化结论 → 写审计 → 按结论自动落状态。
///
/// - 只有 `supports` 且 `evidence_refs` 非空且全部属于本次提供的证据 id 时，才由 approver 落 `verified`；
/// - `contradicts` / `insufficient` 保持未验证状态并写清晰中文备注，交人工复核；
/// - 人工已定性（verified / false_positive）的 finding 不自动覆盖状态。
pub async fn evaluate_finding(
    state: &Arc<AppState>,
    session_id: &str,
    finding: &wc_store::BoardFinding,
) -> Result<FindingReviewOutcome, HttpError> {
    let settings = settings_map(state).await?;
    if !wc_core::settings::bool_or(
        settings.get("approvals.model_auto_finding"),
        "approvals.model_auto_finding",
    ) {
        return Err(HttpError::new(
            wc_core::ErrorCode::Validation,
            "未启用 `approvals.model_auto_finding`：请在设置中开启 finding 审核",
        ));
    }
    let runtime = load_runtime(state, Some(session_id)).await?;
    if !runtime.is_explicitly_bound(Role::Approver) || !runtime.has_role(Role::Approver) {
        return Err(HttpError::new(
            wc_core::ErrorCode::RoleProfileMissing,
            "approver 角色未显式绑定可用模型 Profile",
        ));
    }
    let body_chars = wc_core::settings::int_or(
        settings.get("review.evidence_body_chars"),
        "review.evidence_body_chars",
    )
    .clamp(200, 100_000) as usize;
    let timeout_secs = wc_core::settings::int_or(
        settings.get("approvals.model_auto_timeout_seconds"),
        "approvals.model_auto_timeout_seconds",
    )
    .clamp(5, 300) as u64;
    let current = state
        .store
        .get_finding_review(&finding.id)
        .await
        .map_err(HttpError::from)?
        .unwrap_or(FindingReview {
            finding_id: finding.id.clone(),
            verification_status: "unverified".to_string(),
            poe_level: "poc".to_string(),
            verification_note: None,
            evidence_ids: Vec::new(),
            verified_by: None,
            verified_at: None,
            retest_count: 0,
            retest_task_id: None,
            last_retested_at: None,
        });
    // 只使用 finding 已关联的证据（由 finding_created/fact 流程强校验写入），不再兜底抓无关证据。
    let evidence_ids = current.evidence_ids.clone();
    let evidence_blocks = finding_evidence_blocks(state, &evidence_ids, body_chars).await;
    let user = format!(
        "finding id：{}\n类型：{}\n内容：\n{}\n核验状态：{}\n证据清单（id 共 {} 条，含元数据与正文采样）：\n{}",
        finding.id,
        finding.kind,
        truncate(&finding.content, 3_000),
        current.verification_status,
        evidence_ids.len(),
        evidence_blocks
    );
    let call = runtime.complete_json::<FindingAssessment>(
        Role::Approver,
        FINDING_SYSTEM,
        &user,
        Some(APPROVER_MAX_OUTPUT),
    );
    let (assessment, _meta) =
        match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), call).await {
            Ok(Ok((assessment, meta))) => (assessment, meta),
            Ok(Err(error)) => {
                return Err(HttpError::new(
                    wc_core::ErrorCode::ProviderError,
                    format!("approver 审核失败: {}", error.summary()),
                ));
            }
            Err(_) => {
                return Err(HttpError::new(
                    wc_core::ErrorCode::ProviderTimeout,
                    format!("approver 审核超时（{timeout_secs}s）"),
                ));
            }
        };

    let confidence = assessment.confidence_or_zero();
    let conclusion = assessment.conclusion_lower();
    let reason = if assessment.reason.trim().is_empty() {
        "（模型未给出理由）".to_string()
    } else {
        truncate(assessment.reason.trim(), 500)
    };
    let valid_refs: Vec<String> = assessment
        .evidence_refs
        .iter()
        .filter(|id| evidence_ids.contains(id))
        .cloned()
        .collect();
    let valid_evidence = !valid_refs.is_empty()
        && valid_refs.len() == assessment.evidence_refs.len()
        && valid_refs.iter().all(|id| evidence_ids.contains(id));
    // 不符合 schema 的结论按 insufficient 处理（例如 supports 却没给有效证据引用）。
    let effective = match conclusion.as_str() {
        "supports" if valid_evidence => "supports",
        "supports" => "insufficient",
        "contradicts" => "contradicts",
        _ => "insufficient",
    };
    let recorded_decision = format!("{effective} (raw={conclusion})");
    let _ = state
        .store
        .insert_approval_decision(NewApprovalDecision {
            approval_id: None,
            session_id: session_id.to_string(),
            run_id: None,
            tool_name: "finding_review".to_string(),
            args_hash: None,
            risk: None,
            rule_hit: None,
            decision: recorded_decision,
            decided_by: "model".to_string(),
            reason: Some(reason.clone()),
            details_json: Some(
                json!({
                    "finding_id": finding.id,
                    "conclusion": conclusion,
                    "effective": effective,
                    "confidence": confidence,
                    "evidence_refs": assessment.evidence_refs,
                    "valid_evidence": valid_evidence,
                    "reason": reason,
                })
                .to_string(),
            ),
        })
        .await;

    let mut applied = false;
    let mut updated = None;
    if matches!(
        current.verification_status.as_str(),
        "unverified" | "needs_retest"
    ) {
        let now = wc_core::clock::now_rfc3339();
        match effective {
            "supports" => {
                let note = format!(
                    "审核模型判定证据支持（置信 {confidence:.2}）：{reason}（引用证据：{}）",
                    valid_refs.join(", ")
                );
                if let Ok(Some(review)) = state
                    .store
                    .update_finding_verification(
                        &finding.id,
                        VerificationActor::Approver,
                        FindingVerificationPatch {
                            verification_status: Some("verified".to_string()),
                            verification_note: Some(note.clone()),
                            verified_by: Some("approver".to_string()),
                            verified_at: Some(now),
                            ..FindingVerificationPatch::default()
                        },
                    )
                    .await
                {
                    let _ = state
                        .store
                        .add_finding_verification(NewFindingVerification {
                            finding_id: finding.id.clone(),
                            action: "verify".to_string(),
                            from_status: Some(current.verification_status.clone()),
                            to_status: "verified".to_string(),
                            poe_level: Some(review.poe_level.clone()),
                            note: Some(note),
                            evidence_ids: valid_refs.clone(),
                            actor: Some("approver".to_string()),
                            task_id: None,
                        })
                        .await;
                    updated = Some(review);
                    applied = true;
                }
            }
            "contradicts" => {
                let note = format!(
                    "审核模型认为证据不支持该结论（置信 {confidence:.2}）：{reason}；建议人工复核或标记误报"
                );
                if let Ok(Some(review)) = state
                    .store
                    .update_finding_verification(
                        &finding.id,
                        VerificationActor::Approver,
                        FindingVerificationPatch {
                            verification_note: Some(note.clone()),
                            ..FindingVerificationPatch::default()
                        },
                    )
                    .await
                {
                    let _ = state
                        .store
                        .add_finding_verification(NewFindingVerification {
                            finding_id: finding.id.clone(),
                            action: "model_contradict".to_string(),
                            from_status: Some(current.verification_status.clone()),
                            to_status: current.verification_status.clone(),
                            poe_level: Some(review.poe_level.clone()),
                            note: Some(note),
                            evidence_ids: evidence_ids.clone(),
                            actor: Some("approver".to_string()),
                            task_id: None,
                        })
                        .await;
                    updated = Some(review);
                    applied = true;
                }
            }
            _ => {
                let note = if conclusion == "supports" && !valid_evidence {
                    format!(
                        "审核模型声称证据支持，但未给出有效证据引用（置信 {confidence:.2}）：{reason}；需要人工复核并补充证据"
                    )
                } else {
                    format!(
                        "审核模型认为证据不足（置信 {confidence:.2}）：{reason}；请补充能直接支撑结论的原始证据"
                    )
                };
                if let Ok(Some(review)) = state
                    .store
                    .update_finding_verification(
                        &finding.id,
                        VerificationActor::Approver,
                        FindingVerificationPatch {
                            verification_note: Some(note.clone()),
                            ..FindingVerificationPatch::default()
                        },
                    )
                    .await
                {
                    let _ = state
                        .store
                        .add_finding_verification(NewFindingVerification {
                            finding_id: finding.id.clone(),
                            action: "model_insufficient".to_string(),
                            from_status: Some(current.verification_status.clone()),
                            to_status: current.verification_status.clone(),
                            poe_level: Some(review.poe_level.clone()),
                            note: Some(note),
                            evidence_ids: evidence_ids.clone(),
                            actor: Some("approver".to_string()),
                            task_id: None,
                        })
                        .await;
                    updated = Some(review);
                    applied = true;
                }
            }
        }
    }
    Ok(FindingReviewOutcome {
        assessment,
        review: updated.or(Some(current)),
        applied,
    })
}

/// 后台自动审核一条 finding（由 finding 创建后触发；不阻塞创建调用方）。
///
/// 仅在 `approvals.model_auto_finding` 开启且 approver 已显式绑定时调用模型；
/// 未绑定/关闭/失败只记日志，不影响 finding 创建（后续仍可人工在复核页发起）。
pub async fn auto_review_finding(state: Arc<AppState>, finding_id: String) {
    let settings = match settings_map(&state).await {
        Ok(settings) => settings,
        Err(error) => {
            tracing::debug!(error = %error.0.message, finding = %finding_id, "finding 自动审核读取设置失败");
            return;
        }
    };
    if !wc_core::settings::bool_or(
        settings.get("approvals.model_auto_finding"),
        "approvals.model_auto_finding",
    ) {
        return;
    }
    let finding = match state.store.get_board_finding(&finding_id).await {
        Ok(Some(finding)) => finding,
        Ok(None) => return,
        Err(error) => {
            tracing::debug!(%error, finding = %finding_id, "finding 自动审核读取 finding 失败");
            return;
        }
    };
    let session_id = finding.session_id.clone();
    match evaluate_finding(&state, &session_id, &finding).await {
        Ok(outcome) => {
            tracing::info!(
                finding = %finding_id,
                conclusion = %outcome.assessment.conclusion,
                confidence = ?outcome.assessment.confidence,
                applied = outcome.applied,
                "finding 自动审核完成"
            );
        }
        Err(error) => {
            tracing::debug!(
                finding = %finding_id,
                error = %error.0.message,
                "finding 自动审核跳过（approver 未绑定或未启用）"
            );
        }
    }
}

/// 审批工作台：列出 `approver` 角色与模型审批相关设置（前端展示/提示用）。
pub async fn approver_status(state: &Arc<AppState>) -> Value {
    let settings = settings_map(state).await.unwrap_or_default();
    json!({
        "approver_bound": state
            .store
            .list_role_bindings()
            .await
            .map(|bindings| bindings.iter().any(|binding| binding.role == Role::Approver && !binding.profile.trim().is_empty()))
            .unwrap_or(false),
        "auto_enabled": wc_core::settings::bool_or(settings.get("approvals.model_auto_enabled"), "approvals.model_auto_enabled"),
        "auto_max_risk": settings.get("approvals.model_auto_max_risk").cloned().unwrap_or(json!("high")),
        "evidence_enabled": wc_core::settings::bool_or(settings.get("approvals.model_auto_evidence"), "approvals.model_auto_evidence"),
        "finding_enabled": wc_core::settings::bool_or(settings.get("approvals.model_auto_finding"), "approvals.model_auto_finding"),
        "finding_min_confidence": AUTO_REVIEW_MIN_CONFIDENCE,
        "timeout_seconds": wc_core::settings::int_or(settings.get("approvals.model_auto_timeout_seconds"), "approvals.model_auto_timeout_seconds"),
    })
}

