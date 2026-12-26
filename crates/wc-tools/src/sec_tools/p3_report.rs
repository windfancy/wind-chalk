//! P3 报告与复测闭环工具：Markdown 报告渲染、复测上下文读取、复测结论落库。

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::scope::ToolContext;
use crate::sec_tools::core::invoke_async;

const VERDICTS: &[&str] = &["still_vulnerable", "fixed", "not_reproduced", "inconclusive"];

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

pub struct ReportRenderTool;

#[async_trait]
impl Tool for ReportRenderTool {
    fn name(&self) -> &str {
        "report_render"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "report_render".into(),
            description: "汇总本会话 finding、审核状态、资产与证据 ID 生成 Markdown 报告（可选写入工作目录文件）。".into(),
            parameters: schema(
                json!({
                    "title": { "type": "string", "description": "报告标题" },
                    "out_path": { "type": "string", "description": "可选：相对 workdir 的输出路径（不传则只返回正文）" },
                    "finding_ids": { "type": "array", "items": {"type": "string"}, "description": "可选：仅包含指定 finding" }
                }),
                &[],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        if let Some(path) = args.get("out_path").and_then(Value::as_str)
            && let Err(error) = crate::scope::resolve_in_scope(ctx, path)
        {
            return ToolOutcome::failed(wc_core::ErrorCode::ScopeViolation, error.to_string());
        }
        invoke_async(
            &ctx.env,
            "report_render",
            json!({
                "title": args.get("title").and_then(Value::as_str),
                "out_path": args.get("out_path").and_then(Value::as_str),
                "finding_ids": string_array(&args, "finding_ids"),
                "workdir": ctx.workdir.to_string_lossy().to_string(),
            }),
        )
        .await
    }
}

pub struct RetestContextTool;

#[async_trait]
impl Tool for RetestContextTool {
    fn name(&self) -> &str {
        "retest_context"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "retest_context".into(),
            description: "读取某条 finding 的原始证据快照、POE/验证状态、证据 ID 与复测历史。"
                .into(),
            parameters: schema(json!({"finding_id": {"type": "string"}}), &["finding_id"]),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(finding_id) = args.get("finding_id").and_then(Value::as_str) else {
            return bad_args("缺少参数 finding_id");
        };
        invoke_async(
            &ctx.env,
            "retest_context",
            json!({"finding_id": finding_id}),
        )
        .await
    }
}

pub struct RetestResultTool;

#[async_trait]
impl Tool for RetestResultTool {
    fn name(&self) -> &str {
        "retest_result"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "retest_result".into(),
            description:
                "保存漏洞复测结论（still_vulnerable / fixed / not_reproduced / inconclusive），写入 fix_status（修复复测状态），不直接改动漏洞真实性核验状态。"
                    .into(),
            parameters: schema(
                json!({
                    "finding_id": { "type": "string" },
                    "verdict": { "type": "string", "enum": ["still_vulnerable", "fixed", "not_reproduced", "inconclusive"], "description": "still_vulnerable / fixed / not_reproduced / inconclusive" },
                    "summary": { "type": "string", "description": "复测步骤、实际观察与结论依据" },
                    "evidence_ids": { "type": "array", "items": {"type": "string"} }
                }),
                &["finding_id", "verdict", "summary"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(finding_id) = args.get("finding_id").and_then(Value::as_str) else {
            return bad_args("缺少参数 finding_id");
        };
        let Some(verdict) = args.get("verdict").and_then(Value::as_str) else {
            return bad_args("缺少参数 verdict");
        };
        if !VERDICTS.contains(&verdict) {
            return bad_args(format!("verdict 只能是 {} 之一", VERDICTS.join("/")));
        }
        let Some(summary) = args
            .get("summary")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
        else {
            return bad_args("缺少复测说明 summary");
        };
        invoke_async(
            &ctx.env,
            "retest_result",
            json!({
                "finding_id": finding_id,
                "verdict": verdict,
                "summary": summary,
                "evidence_ids": string_array(&args, "evidence_ids"),
            }),
        )
        .await
    }
}

pub fn all_p3_report_tools() -> Vec<std::sync::Arc<dyn Tool>> {
    vec![
        std::sync::Arc::new(ReportRenderTool),
        std::sync::Arc::new(RetestContextTool),
        std::sync::Arc::new(RetestResultTool),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ToolStatus;

    #[tokio::test]
    async fn retest_result_validates_verdict_and_summary() {
        let env = std::sync::Arc::new(crate::FakeToolEnv::default());
        let ctx = ToolContext::new(".").with_env(env.clone());
        let bad = RetestResultTool
            .call(
                &ctx,
                json!({"finding_id": "find_1", "verdict": "bogus", "summary": "x"}),
            )
            .await;
        assert_eq!(bad.status, ToolStatus::Failed);
        let ok = RetestResultTool
            .call(
                &ctx,
                json!({"finding_id": "find_1", "verdict": "fixed", "summary": "补丁已验证"}),
            )
            .await;
        assert!(ok.is_ok(), "{}", ok.output);
        assert_eq!(env.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn report_render_rejects_out_of_scope_output() {
        let env = std::sync::Arc::new(crate::FakeToolEnv::default());
        let ctx = ToolContext::new(".").with_env(env);
        let bad = ReportRenderTool
            .call(&ctx, json!({"out_path": "../../evil.md"}))
            .await;
        assert_eq!(bad.status, ToolStatus::Failed);
    }
}
