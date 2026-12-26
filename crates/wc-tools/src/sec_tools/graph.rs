//! 探索图工具（0.3.3）：记录事实 / 态势总览 / 节点详情 / 未覆盖资产。
//!
//! 所有数据操作经 `ToolEnv` 回调落到 `exploration_facts` / `exploration_edges` /
//! `exploration_anchors`（由服务层实现，工具层不直接访问存储）。

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::scope::ToolContext;

use super::core::invoke_async;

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

fn string_list(value: Option<&Value>) -> Result<Vec<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::new();
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err("数组元素必须是字符串".to_string());
                };
                let text = text.trim();
                if !text.is_empty() && !out.iter().any(|existing| existing == text) {
                    out.push(text.to_string());
                }
            }
            Ok(out)
        }
        Some(_) => Err("必须是字符串数组".to_string()),
    }
}

// ---------------------------------------------------------------- record_fact

pub struct RecordFactTool;

#[async_trait]
impl Tool for RecordFactTool {
    fn name(&self) -> &str {
        "record_fact"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "record_fact".into(),
            description: "记录一条结构化情报（kind=fact 已确认 / negative 已否定），可锚定资产、引用证据、关联计划节点；供其他节点、子代理与重规划共享，避免重复已否定方向。".into(),
            parameters: schema(
                json!({
                    "content": { "type": "string", "description": "事实内容（一句话结论；上限 4000 字符）" },
                    "kind": { "type": "string", "enum": ["fact", "negative"], "description": "fact=已确认情报（默认）；negative=已否定/不可行的方向" },
                    "fact_type": { "type": "string", "description": "可选分类（如 fingerprint / endpoint / auth / negative / result）" },
                    "asset_ids": { "type": "array", "items": { "type": "string" }, "description": "可选：锚定的资产 id（必须是本会话已登记资产）" },
                    "evidence_ids": { "type": "array", "items": { "type": "string" }, "description": "可选：支撑该事实的证据 id" },
                    "node_key": { "type": "string", "description": "可选：产出该事实的计划节点键（写血缘 node --yields--> fact）" }
                }),
                &["content"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(content) = args.get("content").and_then(Value::as_str) else {
            return bad_args("缺少参数 content");
        };
        let content = content.trim();
        if content.is_empty() {
            return bad_args("content 不能为空");
        }
        if content.chars().count() > 4000 {
            return bad_args("content 过长（上限 4000 字符）");
        }
        let kind = args
            .get("kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("fact");
        if !matches!(kind, "fact" | "negative") {
            return bad_args(format!("kind 只能是 fact / negative，收到: {kind}"));
        }
        let asset_ids = match string_list(args.get("asset_ids")) {
            Ok(items) => items,
            Err(error) => return bad_args(format!("asset_ids {error}")),
        };
        let evidence_ids = match string_list(args.get("evidence_ids")) {
            Ok(items) => items,
            Err(error) => return bad_args(format!("evidence_ids {error}")),
        };
        if asset_ids.len() > 50 || evidence_ids.len() > 50 {
            return bad_args("asset_ids / evidence_ids 各最多 50 项");
        }
        let fact_type = args
            .get("fact_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        let node_key = args
            .get("node_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        invoke_async(
            &ctx.env,
            "fact_record",
            json!({
                "content": content,
                "kind": kind,
                "fact_type": fact_type,
                "asset_ids": asset_ids,
                "evidence_ids": evidence_ids,
                "node_key": node_key,
            }),
        )
        .await
    }
}

// ---------------------------------------------------------------- graph_overview

pub struct GraphOverviewTool;

#[async_trait]
impl Tool for GraphOverviewTool {
    fn name(&self) -> &str {
        "graph_overview"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "graph_overview".into(),
            description: "探索态势蒸馏：已确认/已否定事实与近期发现、资产覆盖摘要（含被测节点）、未覆盖资产、子代理摘要。".into(),
            parameters: schema(json!({}), &[]),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, _args: Value) -> ToolOutcome {
        invoke_async(&ctx.env, "graph_overview", json!({})).await
    }
}

// ---------------------------------------------------------------- node_detail

pub struct NodeDetailTool;

#[async_trait]
impl Tool for NodeDetailTool {
    fn name(&self) -> &str {
        "node_detail"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "node_detail".into(),
            description: "查看计划节点或事实的详情：节点定义/验收/判定、关联事实、血缘边与资产锚点（node_key 与 fact_id 至少给一个）。".into(),
            parameters: schema(
                json!({
                    "node_key": { "type": "string", "description": "计划节点键（如 T1）" },
                    "fact_id": { "type": "string", "description": "探索事实 id（efact_...）" }
                }),
                &[],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let node_key = args
            .get("node_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let fact_id = args
            .get("fact_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty());
        if node_key.is_none() && fact_id.is_none() {
            return bad_args("node_key 与 fact_id 至少提供一个");
        }
        invoke_async(
            &ctx.env,
            "node_detail",
            json!({"node_key": node_key, "fact_id": fact_id}),
        )
        .await
    }
}

// ---------------------------------------------------------------- list_untested_assets

pub struct ListUntestedAssetsTool;

#[async_trait]
impl Tool for ListUntestedAssetsTool {
    fn name(&self) -> &str {
        "list_untested_assets"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_untested_assets".into(),
            description: "列出尚未被任何节点/事实/发现锚定、也没有事实/流量/证据的未覆盖资产（优先安排验证）。".into(),
            parameters: schema(json!({}), &[]),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, _args: Value) -> ToolOutcome {
        invoke_async(&ctx.env, "untested_assets", json!({})).await
    }
}

/// 探索图工具全集（4 个）。
pub fn all_graph_tools() -> Vec<std::sync::Arc<dyn Tool>> {
    vec![
        std::sync::Arc::new(RecordFactTool),
        std::sync::Arc::new(GraphOverviewTool),
        std::sync::Arc::new(NodeDetailTool),
        std::sync::Arc::new(ListUntestedAssetsTool),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::FakeToolEnv;
    use crate::registry::ToolStatus;

    #[tokio::test]
    async fn record_fact_validates_content_kind_and_lists() {
        let env = std::sync::Arc::new(FakeToolEnv::default());
        let ctx = ToolContext::new(".").with_env(env.clone());

        let missing = RecordFactTool.call(&ctx, json!({})).await;
        assert_eq!(missing.status, ToolStatus::Failed);
        let blank = RecordFactTool.call(&ctx, json!({"content": "   "})).await;
        assert_eq!(blank.status, ToolStatus::Failed);
        let bad_kind = RecordFactTool
            .call(&ctx, json!({"content": "x", "kind": "finding"}))
            .await;
        assert_eq!(bad_kind.status, ToolStatus::Failed);
        let bad_assets = RecordFactTool
            .call(&ctx, json!({"content": "x", "asset_ids": "asset_1"}))
            .await;
        assert_eq!(bad_assets.status, ToolStatus::Failed);

        let ok = RecordFactTool
            .call(
                &ctx,
                json!({
                    "content": "  /api/order 低权可读  ",
                    "kind": "fact",
                    "asset_ids": ["asset_1", "asset_1", "asset_2"],
                    "evidence_ids": ["ev_1"],
                    "node_key": "T1"
                }),
            )
            .await;
        assert!(ok.is_ok(), "{}", ok.output);
        let calls = env.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "fact_record");
        assert_eq!(calls[0].1["content"], "/api/order 低权可读");
        assert_eq!(calls[0].1["asset_ids"], json!(["asset_1", "asset_2"]));
        assert_eq!(calls[0].1["node_key"], "T1");
    }

    #[tokio::test]
    async fn node_detail_requires_node_or_fact() {
        let env = std::sync::Arc::new(FakeToolEnv::default());
        let ctx = ToolContext::new(".").with_env(env.clone());
        let empty = NodeDetailTool.call(&ctx, json!({})).await;
        assert_eq!(empty.status, ToolStatus::Failed);
        let ok = NodeDetailTool
            .call(&ctx, json!({"fact_id": "efact_1"}))
            .await;
        assert!(ok.is_ok(), "{}", ok.output);
        assert_eq!(env.calls.lock().unwrap()[0].0, "node_detail");
    }

    #[tokio::test]
    async fn overview_and_untested_delegate_to_env() {
        let env = std::sync::Arc::new(FakeToolEnv::default());
        let ctx = ToolContext::new(".").with_env(env.clone());
        assert!(GraphOverviewTool.call(&ctx, json!({})).await.is_ok());
        assert!(ListUntestedAssetsTool.call(&ctx, json!({})).await.is_ok());
        let calls = env.calls.lock().unwrap();
        assert_eq!(calls[0].0, "graph_overview");
        assert_eq!(calls[1].0, "untested_assets");
    }
}
