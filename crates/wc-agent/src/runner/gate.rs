//! 由 `runner.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// 审批门：返回 `Some(拒绝的 outcome)` 表示不要执行；`None` 表示可以执行。
pub(super) async fn gate_check(
    spec: &RunSpec,
    call: &wc_llm::ToolCall,
    risk: RiskLevel,
    args: &Value,
    workdir: &str,
    approved: &mut bool,
) -> Option<ToolOutcome> {
    // rate_policy：限速先于 gate 判空执行（`spec.gate = None` 时也生效）；桶 key 按会话隔离。
    if let Some(env) = &spec.env {
        let key = format!("{}:{}", spec.session_id, call.name);
        let rate_call = env.invoke("rate_acquire", json!({"key": key}));
        let rate_result = tokio::select! {
            _ = spec.cancel.cancelled() => return Some(ToolOutcome::cancelled()),
            result = tokio::time::timeout(spec.tool_timeout, rate_call) => result,
        };
        match rate_result {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                return Some(ToolOutcome::failed(ErrorCode::RateLimited, error));
            }
            Err(_) => return Some(ToolOutcome::timeout("工具调用速率等待超时")),
        }
    }
    let gate = spec.gate.clone()?;
    let hash = args_hash(&call.name, args);
    let scope = scope_key(&call.name, args, workdir);

    match gate.evaluate_scoped(&call.name, risk, args, workdir) {
        // 审批门判定 Allow（风险未超上限 / 策略放行 / 会话授权命中）即为已批准：
        // 注册表不再因原始风险档超过上限而二次拒绝（审批结果是最终结果）。
        GateOutcome::Allow => {
            *approved = true;
            None
        }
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
                    details: None,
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
                *approved = true;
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
                        details: None,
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
            let resolution = match spec.approvals.clone() {
                Some(handler) => {
                    let wait = handler.decide_resolved(request);
                    tokio::select! {
                        _ = spec.cancel.cancelled() => {
                            publish(
                                spec,
                                Channel::Execution,
                                "approval.resolved",
                                "tool_gateway",
                                json!({
                                    "approval_id": approval_id,
                                    "tool_call_id": call.id,
                                    "tool_name": call.name,
                                    "decision": "deny",
                                    "decided_by": "cancelled",
                                    "reason": "运行已取消",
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
                                    rule_hit: rule_hit.clone(),
                                    decision: "deny".to_string(),
                                    decided_by: "cancelled".to_string(),
                                    reason: Some("运行已取消".to_string()),
                                    details: None,
                                })
                                .await;
                            return Some(ToolOutcome::cancelled());
                        }
                        result = tokio::time::timeout(
                            gate.config().approval_timeout,
                            wait,
                        ) => match result {
                            Ok(resolution) => resolution,
                            Err(_) => wc_tools::ApprovalResolution {
                                decision: ApprovalDecision::Deny,
                                decided_by: "timeout".to_string(),
                                reason: Some("审批超时，按拒绝处理".to_string()),
                                details: None,
                            },
                        },
                    }
                }
                None => wc_tools::ApprovalResolution {
                    decision: ApprovalDecision::Deny,
                    decided_by: "system".to_string(),
                    reason: Some("没有可用的审批处理器".to_string()),
                    details: None,
                },
            };
            let decision = resolution.decision;
            let decided_by = resolution.decided_by.clone();
            let reason = resolution.reason.clone();
            let details = resolution.details.clone().map(|value| value.to_string());
            // 审批参数防篡改由审批入口按 args_hash 校验（/decide 提交的 hash 必须与审批一致）。
            let effective = decision;
            match effective {
                ApprovalDecision::AllowSession => {
                    *approved = true;
                    gate.grant(&call.name, &scope);
                }
                ApprovalDecision::AllowOnce => *approved = true,
                ApprovalDecision::Deny => {}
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
                    decided_by: decided_by.clone(),
                    reason,
                    details,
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
