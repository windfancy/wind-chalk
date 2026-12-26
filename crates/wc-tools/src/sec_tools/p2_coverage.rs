//! P2 覆盖度报告：基于资产、事实与流量记录统计授权范围内已测/未测资产。

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::scope::ToolContext;
use crate::sec_tools::core::invoke_async;

pub struct CoverageReportTool;

#[async_trait]
impl Tool for CoverageReportTool {
    fn name(&self) -> &str {
        "coverage_report"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "coverage_report".into(),
            description:
                "统计授权范围内资产与端点的测试覆盖度（有事实/流量/证据者为已测），列出未覆盖资产。"
                    .into(),
            parameters: schema(json!({}), &[]),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, _args: Value) -> ToolOutcome {
        invoke_async(&ctx.env, "coverage_report", json!({})).await
    }
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

pub fn all_p2_coverage_tools() -> Vec<std::sync::Arc<dyn Tool>> {
    vec![std::sync::Arc::new(CoverageReportTool)]
}
