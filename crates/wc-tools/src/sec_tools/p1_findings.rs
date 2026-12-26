//! P1 漏洞/发现记录工具：与审批工作台（board_findings / finding_reviews）双向接线。

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::scope::ToolContext;
use crate::sec_tools::core::invoke_async;

/// 模型侧只能申请的状态（verified / false_positive 只能由 approver 内部路径或人工核验落库）。
const VERIFICATION_STATUSES: &[&str] = &["unverified", "needs_retest"];
const POE_LEVELS: &[&str] = &["poc", "exploit", "confirmed"];

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn bad_args(message: impl Into<String>) -> ToolOutcome {
    ToolOutcome::failed(wc_core::ErrorCode::ToolArgs, message)
}

fn string_array(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub struct FindingRecordTool;

#[async_trait]
impl Tool for FindingRecordTool {
    fn name(&self) -> &str {
        "finding_record"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "finding_record".into(),
            description:
                "登记一条共享数据/漏洞发现，并可绑定证据 ID 与 POE 等级（进入审批工作台）。".into(),
            parameters: schema(
                json!({
                    "content": { "type": "string", "description": "发现正文（含触发条件、影响与证据说明）" },
                    "kind": { "type": "string", "description": "fact / insight / risk / decision / finding，默认 finding" },
                    "severity": { "type": "string", "description": "critical / high / medium / low / info" },
                    "poe": { "type": "string", "description": "poc / exploit / confirmed，默认 poc" },
                    "evidence_ids": { "type": "array", "items": {"type": "string"} },
                    "source": { "type": "string", "description": "可选：来源工具或资产" }
                }),
                &["content"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(content) = args.get("content").and_then(Value::as_str) else {
            return bad_args("缺少参数 content");
        };
        if content.trim().is_empty() {
            return bad_args("content 不能为空");
        }
        let poe = args.get("poe").and_then(Value::as_str).unwrap_or("poc");
        if !POE_LEVELS.contains(&poe) {
            return bad_args(format!("poe 只能是 {} 之一", POE_LEVELS.join("/")));
        }
        let severity = args.get("severity").and_then(Value::as_str).unwrap_or("");
        if !severity.is_empty()
            && !["critical", "high", "medium", "low", "info"].contains(&severity)
        {
            return bad_args("severity 非法");
        }
        invoke_async(
            &ctx.env,
            "finding_record",
            json!({
                "content": content,
                "kind": args.get("kind").and_then(Value::as_str).unwrap_or("finding"),
                "severity": severity,
                "poe": poe,
                "evidence_ids": string_array(&args, "evidence_ids"),
                "source": args.get("source").and_then(Value::as_str),
            }),
        )
        .await
    }
}

pub struct FindingUpdateTool;

#[async_trait]
impl Tool for FindingUpdateTool {
    fn name(&self) -> &str {
        "finding_update"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "finding_update".into(),
            description: "更新审批工作台里某条 finding 的验证备注、POE 或证据绑定（模型只能申请 unverified / needs_retest；verified 由自动审核或人工核验给出，模型不能自证）。".into(),
            parameters: schema(
                json!({
                    "id": { "type": "string", "description": "board_findings 行 ID" },
                    "verification_status": { "type": "string", "enum": ["unverified", "needs_retest"], "description": "unverified / needs_retest（verified / false_positive 由自动审核或人工核验完成，模型不可设置）" },
                    "poe_level": { "type": "string", "description": "poc / exploit / confirmed" },
                    "verification_note": { "type": "string" },
                    "evidence_ids": { "type": "array", "items": {"type": "string"} }
                }),
                &["id"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        if args.get("id").and_then(Value::as_str).is_none() {
            return bad_args("缺少参数 id");
        }
        if let Some(status) = args.get("verification_status").and_then(Value::as_str)
            && !VERIFICATION_STATUSES.contains(&status)
        {
            return bad_args("verification_status 非法");
        }
        if let Some(poe) = args.get("poe_level").and_then(Value::as_str)
            && !POE_LEVELS.contains(&poe)
        {
            return bad_args("poe_level 非法");
        }
        invoke_async(&ctx.env, "finding_update", args).await
    }
}

pub struct FindingBindEvidenceTool;

#[async_trait]
impl Tool for FindingBindEvidenceTool {
    fn name(&self) -> &str {
        "finding_bind_evidence"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "finding_bind_evidence".into(),
            description: "把证据 ID 追加绑定到某条 finding（去重，不覆盖已有证据）。".into(),
            parameters: schema(
                json!({
                    "id": { "type": "string", "description": "board_findings 行 ID" },
                    "evidence_ids": { "type": "array", "items": {"type": "string"} }
                }),
                &["id", "evidence_ids"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(id) = args.get("id").and_then(Value::as_str) else {
            return bad_args("缺少参数 id");
        };
        let evidence_ids = string_array(&args, "evidence_ids");
        if evidence_ids.is_empty() {
            return bad_args("evidence_ids 不能为空");
        }
        invoke_async(
            &ctx.env,
            "finding_bind_evidence",
            json!({"id": id, "evidence_ids": evidence_ids}),
        )
        .await
    }
}

pub fn all_p1_finding_tools() -> Vec<std::sync::Arc<dyn Tool>> {
    vec![
        std::sync::Arc::new(FindingRecordTool),
        std::sync::Arc::new(FindingUpdateTool),
        std::sync::Arc::new(FindingBindEvidenceTool),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ToolStatus;

    #[tokio::test]
    async fn finding_record_validates_poe_and_content() {
        let env = std::sync::Arc::new(crate::FakeToolEnv::default());
        let ctx = ToolContext::new(".").with_env(env.clone());
        let bad = FindingRecordTool
            .call(&ctx, json!({"content": "x", "poe": "bogus"}))
            .await;
        assert_eq!(bad.status, ToolStatus::Failed);
        let ok = FindingRecordTool
            .call(
                &ctx,
                json!({"content": "发现 XSS", "poe": "poc", "evidence_ids": ["ev_1"]}),
            )
            .await;
        assert!(ok.is_ok(), "{}", ok.output);
        assert_eq!(env.calls.lock().unwrap().len(), 1);
    }
}
