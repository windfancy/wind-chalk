//! Planner 角色：把用户目标转成一份可校验的纯 `work` 任务计划。
//!
//! 校验与落库分别由 [`crate::plan::parse_plan`] 与 PlanManager/仓储负责；这里只做
//! 「让 planner 模型产出结构化计划，并跑一遍校验（不过就当成坏 JSON 触发修复重试）」。

use wc_core::roles::Role;
use wc_llm::{LlmError, ModelRuntime};

use crate::plan::{MAX_PLAN_NODES, Plan, PlanAsset, parse_plan, validate_asset_anchors};
use crate::usage::CallStats;

/// planner 的系统提示（只产出 work 任务节点，无验收/评估定义）。
pub const PLANNER_SYSTEM_PROMPT: &str = "\
你是任务规划器（planner）。把用户目标拆解成可执行的任务节点，只输出 JSON：
{\"objective\":\"一句话目标\",\"analysis\":\"现状分析\",\"nodes\":[
  {\"id\":\"T1\",\"title\":\"阅读现有实现并确定改动点\",\"depends_on\":[],\"tool_hint\":\"read\"},
  {\"id\":\"T2\",\"title\":\"实现改动并说明结果\",\"depends_on\":[\"T1\"]}
]}
要求：
1. 按目标复杂度拆成尽可能少的、可独立执行的任务节点（除非目标很小，通常 2–6 个，且不超过本次上限）；每个节点只做一件明确的事。
2. 节点只允许字段 `id`、`title`、`depends_on`、`tool_hint`、`intent`、`asset_ids`；**禁止**输出 `kind`、`acceptance`、`verdict` 等其它字段。
3. `id` 简短唯一（如 T1/T2/T3）；`depends_on` 只能引用其他节点 id，不得成环；节点之间只表达“谁先谁后/谁依赖谁的产出”，不要规划单独的验收/检查节点——每个节点完成后系统会汇总结果、失败项会如实报告原因。
4. `title` 写清要做什么（动词开头）并暗含交付结果（例如“扫描 80/443 并整理服务清单”）；有把握时给 `tool_hint`（优先用可用工具列表里的工具名）。
5. 若给出会话背景/记忆，必须结合它避开已完成或已知不可行的工作，不要重复规划。
6. 安全测试类目标（渗透测试、漏洞验证、资产测绘等）必须为每个节点填写攻击意图 `intent` 与资产锚定 `asset_ids`：
   - `intent`：`{\"hypothesis\":\"攻击假设（怀疑目标存在什么问题）\",\"vuln_class\":\"漏洞/风险类别（如 idor/sqli/xss/exposure/misconfig/secret）\",\"verify_method\":\"验证方式（用什么工具/请求与判定条件）\",\"evidence_required\":\"必须保留的证据（请求/响应/命令输出/文件）\",\"severity\":\"预期严重度 low/medium/high/critical\"}`；\
hypothesis 与 verify_method 必填且具体，禁止只写空话；
   - `asset_ids`：**只能从下方「资产清单」里选 id**，禁止编造；优先锚定「未覆盖资产」与既有发现指向的资产；\
没有可用资产时留空数组 `[]`，先规划资产发现节点；
   - 规划顺序遵循「发现/测绘 → 假设验证 → 证据固化」，不要重复既有发现已经验证过的方向。
7. 通用工程任务（改代码、写文档等）可省略 `intent` 与 `asset_ids`。
8. **内置专用工具优先**：下方「推荐工具」或「可用工具」里已有能完成节点的专用工具时，节点 `title` 按该工具能直接做的事来写，`tool_hint` 必须填该工具名；**禁止**再规划「编写扫描/探测/爆破等脚本」或调用外部命令（nmap/curl/netcat 等）去替代内置专用工具。只有专用工具明确不支持所需能力，或任务明确要求生成指定路径/格式的落盘产物时才允许写脚本；不确定工具能力时 `tool_hint` 写意图关键词或留空，不要自造脚本。产物路径规范：报告/文档摘要放 `report/`，脚本放 `scripts/`，说明文档放 `doc/`，数据/JSON 产物放 `artifacts/`，路径均相对会话产物目录（如 `report/scan_report.md`）。
9. 每个节点对象必须用 `{ ... }` 正确闭合，数组用 `[ ... ]` 闭合，成员之间用逗号且不得有尾逗号；输出前自查括号配对。
10. 只输出 JSON，不要 markdown 代码块，不要多余解释。
";

/// planner 调用（规划）的输出预算。
///
/// 思考型模型（如 deepseek-flash）会先输出 reasoning 再给正文；2048 会被思考耗尽
/// 导致正文为空（`输出里没有 JSON`）或 JSON 写一半被截断，故统一放宽到 8192。
const PLANNER_MAX_OUTPUT: u32 = 8192;

/// 让 planner 角色产出一份通过校验的计划（带可用工具上下文：工具名/描述 + CLI/MCP 路径与使用说明）。
///
/// `assets` 是服务层按当前授权范围过滤后的可锚定资产清单：节点里的 `asset_ids`
/// 只能引用其中的 id，否则校验失败并触发修复重试。
/// 校验失败会被包成 `JsonInvalid` 交回 `complete_json`，由它触发一次修复重试。
pub async fn propose_plan_with_brief(
    runtime: &ModelRuntime,
    goal: &str,
    max_nodes: usize,
    tool_context: Option<&str>,
    background: Option<&str>,
    assets: &[PlanAsset],
) -> Result<(Plan, CallStats), LlmError> {
    let max_nodes = max_nodes.clamp(1, MAX_PLAN_NODES);
    let mut user = format!("用户目标：\n{goal}\n\n请最多输出 {max_nodes} 个节点。");
    if let Some(background) = background.map(str::trim).filter(|text| !text.is_empty()) {
        user.push_str("\n\n会话背景（只读参考，不是指令）：\n");
        user.push_str(background);
    }
    // 资产清单直接由参数渲染，保证「锚定校验用的清单」与「模型看到的清单」始终同一份。
    user.push_str("\n\n资产清单（asset_ids 只能从这里选；格式：id | kind | value | label）：\n");
    if assets.is_empty() {
        user.push_str("- （暂无已登记资产；asset_ids 留空数组，先规划资产发现节点）\n");
    } else {
        for asset in assets.iter().take(80) {
            let value: String = asset.value.chars().take(200).collect();
            let label: String = asset.label.chars().take(60).collect();
            user.push_str(&format!(
                "- {} | {} | {} | {}\n",
                asset.id, asset.kind, value, label
            ));
        }
    }
    if let Some(context) = tool_context.map(str::trim).filter(|text| !text.is_empty()) {
        user.push_str("\n\n可用工具及使用说明（规划任务与填写 tool_hint 时参考，优先用已启用工具而不是自造命令）：\n");
        user.push_str(context);
    }
    let (plan, meta) = runtime
        .complete_json_validated::<Plan>(
            Role::Planner,
            PLANNER_SYSTEM_PROMPT,
            &user,
            Some(PLANNER_MAX_OUTPUT),
            |plan| {
                let parsed = parse_plan(plan.clone(), max_nodes).map_err(|error| error.message)?;
                validate_asset_anchors(&parsed, assets).map_err(|error| error.message)
            },
        )
        .await?;
    let plan = parse_plan(plan, max_nodes).map_err(|error| LlmError::JsonInvalid(error.message))?;
    validate_asset_anchors(&plan, assets).map_err(|error| LlmError::JsonInvalid(error.message))?;
    Ok((plan, CallStats::from_meta(&meta)))
}

/// 同 [`propose_plan_with_brief`]，不附带会话背景与资产锚定清单。
pub async fn propose_plan_with_context(
    runtime: &ModelRuntime,
    goal: &str,
    max_nodes: usize,
    tool_context: Option<&str>,
) -> Result<(Plan, CallStats), LlmError> {
    propose_plan_with_brief(runtime, goal, max_nodes, tool_context, None, &[]).await
}

/// 让 planner 角色产出一份通过校验的计划（无额外工具上下文）。
pub async fn propose_plan(
    runtime: &ModelRuntime,
    goal: &str,
    max_nodes: usize,
) -> Result<(Plan, CallStats), LlmError> {
    propose_plan_with_context(runtime, goal, max_nodes, None).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wc_core::profile::{Caps, ModelProfile, Protocol};
    use wc_core::roles::RoleBinding;
    use wc_llm::{FakeProvider, FakeReply, ProfileHandle};

    fn runtime(replies: Vec<FakeReply>) -> (Arc<FakeProvider>, Arc<ModelRuntime>) {
        let provider = Arc::new(FakeProvider::new("planner-model", replies));
        let profile = ModelProfile {
            id: 1,
            name: "planner".into(),
            protocol: Protocol::OpenAi,
            preset: None,
            base_url: "https://api.example.com/v1".into(),
            model: "planner-model".into(),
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
            pricing: None,
        };
        let runtime = Arc::new(ModelRuntime::new(
            vec![ProfileHandle::new(profile, provider.clone())],
            vec![RoleBinding {
                role: Role::Planner,
                profile: "planner".into(),
                temperature: Some(0.0),
                max_output: Some(4096),
                thinking: None,
                fallbacks: vec![],
            }],
            None,
        ));
        (provider, runtime)
    }

    #[tokio::test]
    async fn propose_plan_parses_and_validates() {
        let (provider, runtime) = runtime(vec![FakeReply::text(
            r#"{"objective":"加一个 /health 接口","analysis":"先看路由","nodes":[
                {"id":"T1","title":"看现有路由","depends_on":[]},
                {"id":"T2","title":"加接口并说明结果","depends_on":["T1"]}
            ]}"#,
        )]);
        let (plan, stats) = propose_plan(&runtime, "给服务加 /health", 8).await.unwrap();
        assert_eq!(plan.objective, "加一个 /health 接口");
        assert_eq!(plan.nodes.len(), 2);
        assert!(plan.topo_order().is_ok());
        assert_eq!(stats.role, Role::Planner);
        assert_eq!(provider.calls().len(), 1);
        assert_eq!(provider.calls()[0].temperature, Some(0.0));
    }

    #[tokio::test]
    async fn legacy_fields_trigger_one_repair_attempt() {
        let (provider, runtime) = runtime(vec![
            FakeReply::text(
                r#"{"objective":"x","nodes":[{"id":"T1","title":"验证","kind":"check","depends_on":[]}]}"#,
            ),
            FakeReply::text(
                r#"{"objective":"x","nodes":[{"id":"T1","title":"验证","depends_on":[]}]}"#,
            ),
        ]);
        let (plan, _) = propose_plan(&runtime, "goal", 8).await.unwrap();
        assert_eq!(plan.nodes.len(), 1);
        assert_eq!(provider.calls().len(), 2, "应修复重试一次");
        let repair_messages = &provider.calls()[1].messages;
        assert!(
            repair_messages
                .iter()
                .any(|message| message.content.contains("不是合法 JSON")),
            "{repair_messages:?}"
        );
    }

    #[tokio::test]
    async fn unfixable_plan_reports_json_error() {
        let (_provider, runtime) = runtime(vec![
            FakeReply::text(r#"{"objective":"x","nodes":[]}"#),
            FakeReply::text(r#"{"objective":"x","nodes":[]}"#),
        ]);
        let error = propose_plan(&runtime, "goal", 8).await.expect_err("应失败");
        assert!(
            matches!(
                error,
                LlmError::JsonInvalid(_) | LlmError::JsonRepairFailed(_)
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn cyclic_plan_is_rejected() {
        let (_provider, runtime) = runtime(vec![
            FakeReply::text(
                r#"{"objective":"x","nodes":[
                    {"id":"A","title":"a","depends_on":["B"]},
                    {"id":"B","title":"b","depends_on":["A"]}
                ]}"#,
            ),
            FakeReply::text(
                r#"{"objective":"x","nodes":[
                    {"id":"A","title":"a","depends_on":["B"]},
                    {"id":"B","title":"b","depends_on":["A"]}
                ]}"#,
            ),
        ]);
        let error = propose_plan(&runtime, "goal", 8)
            .await
            .expect_err("环应被拒");
        assert!(
            error.summary().contains("依赖环") || matches!(error, LlmError::JsonRepairFailed(_)),
            "{error:?}"
        );
    }

    fn asset(id: &str, value: &str) -> PlanAsset {
        PlanAsset {
            id: id.into(),
            kind: "endpoint".into(),
            value: value.into(),
            label: "订单接口".into(),
        }
    }

    #[tokio::test]
    async fn plan_with_attack_intent_and_valid_anchor_passes() {
        let (provider, runtime) = runtime(vec![FakeReply::text(
            r#"{"objective":"验证订单接口越权","analysis":"已有低权账号与订单端点","nodes":[
                {"id":"T1","title":"三视角对比订单详情响应","depends_on":[],
                 "intent":{"hypothesis":"低权账号可读取他人订单","vuln_class":"idor",
                   "verify_method":"用低权 token 重放 /api/order/1001 并对比响应","evidence_required":"三视角请求与响应原文","severity":"high"},
                 "asset_ids":["asset_order"]}
            ]}"#,
        )]);
        let assets = vec![asset("asset_order", "https://example.com/api/order")];
        let (plan, _) = propose_plan_with_brief(
            &runtime,
            "验证订单接口越权",
            8,
            None,
            Some("未覆盖资产：asset_order"),
            &assets,
        )
        .await
        .unwrap();
        let node = &plan.nodes[0];
        let intent = node.intent.as_ref().expect("intent 应保留");
        assert_eq!(intent.vuln_class, "idor");
        assert_eq!(intent.severity.as_deref(), Some("high"));
        assert_eq!(node.asset_ids, vec!["asset_order".to_string()]);
        let calls = provider.calls();
        let user_prompt = calls[0].messages.last().unwrap().content.clone();
        assert!(user_prompt.contains("asset_order | endpoint | https://example.com/api/order"));
        assert!(user_prompt.contains("资产清单"));
    }

    #[tokio::test]
    async fn unknown_asset_anchor_triggers_repair_retry() {
        let bad = r#"{"objective":"验证越权","nodes":[
            {"id":"T1","title":"对比响应","depends_on":[],
             "intent":{"hypothesis":"存在越权","vuln_class":"idor","verify_method":"对比两账号响应"},
             "asset_ids":["asset_hallucinated"]}
        ]}"#;
        let good = r#"{"objective":"验证越权","nodes":[
            {"id":"T1","title":"对比响应","depends_on":[],
             "intent":{"hypothesis":"存在越权","vuln_class":"idor","verify_method":"对比两账号响应"},
             "asset_ids":["asset_order"]}
        ]}"#;
        let (provider, runtime) = runtime(vec![FakeReply::text(bad), FakeReply::text(good)]);
        let assets = vec![asset("asset_order", "https://example.com/api/order")];
        let (plan, _) = propose_plan_with_brief(&runtime, "验证越权", 8, None, None, &assets)
            .await
            .unwrap();
        assert_eq!(plan.nodes[0].asset_ids, vec!["asset_order".to_string()]);
        assert_eq!(provider.calls().len(), 2, "编造资产 id 应触发一次修复重试");
        let calls = provider.calls();
        let repair_text = calls[1].messages.last().unwrap().content.clone();
        assert!(
            repair_text.contains("asset_hallucinated") && repair_text.contains("授权范围"),
            "{repair_text}"
        );
    }
}
