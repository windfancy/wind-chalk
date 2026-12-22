//! Planner 角色：把用户目标转成一份可校验的计划（M3 起产出 [`crate::plan::Plan`]）。
//!
//! 校验与落库分别由 [`crate::plan::parse_plan`] 与 PlanManager/仓储负责；这里只做
//! 「让 planner 模型产出结构化计划，并跑一遍校验（不过就当成坏 JSON 触发修复重试）」。

use std::collections::HashMap;

use wc_core::roles::Role;
use wc_llm::{LlmError, ModelRuntime};

use crate::plan::{
    MAX_PLAN_NODES, NodeStatus, Plan, PlanAsset, PlanRevision, apply_revision, parse_plan,
    validate_asset_anchors,
};
use crate::usage::CallStats;

/// planner 的系统提示。
pub const PLANNER_SYSTEM_PROMPT: &str = "\
你是任务规划器（planner）。把用户目标拆解成可执行、可验收的任务节点，只输出 JSON：
{\"objective\":\"一句话目标\",\"analysis\":\"现状分析\",\"nodes\":[
  {\"id\":\"T1\",\"title\":\"阅读现有实现并确定改动点\",\"kind\":\"work\",\"depends_on\":[],\"tool_hint\":\"read\",
   \"acceptance\":{\"kind\":\"artifact\",\"path\":\"src/lib.rs\",\"min_bytes\":1}},
  {\"id\":\"C1\",\"title\":\"验证结果\",\"kind\":\"check\",\"depends_on\":[\"T1\"],
   \"acceptance\":{\"kind\":\"command\",\"command\":\"cargo test\",\"expect_exit\":0}}
]}
要求：
1. 按目标复杂度拆成尽可能少的、可独立执行与验收的节点（除非目标很小，通常 2–6 个，且不超过本次上限）：work 节点做实事、check 节点做验收；每个节点只做一件明确的事。
2. 每个节点都必须有 `acceptance`（验收标准），不能省略：
   - work 节点：可用 `{\"kind\":\"artifact\",\"path\":\"相对路径\",\"min_bytes\":1}`（产物文件）、\
`{\"kind\":\"command\",\"command\":\"命令\",\"expect_exit\":0}`（命令可过）或 \
`{\"kind\":\"manual\",\"criteria\":\"可判定的语义判据\"}`；\
     **优先用 artifact / command 确定性验收**；manual 仅当无法用命令/文件判定时使用，且 criteria 必须写出**具体可核验的条件**\
（至少 8 字符，如「报告含所有开放端口清单且字节数不少于200」，禁止只写「验收通过」/「检查完成」这类空话；无判据的计划会被校验拒绝并要求重写）；\
   - check 节点：必须是可判定的 `command` 或 `artifact`（禁止 manual）；
   - `acceptance.command` 由当前平台 shell 执行，必须按平台选工具与语法（Windows 优先 powershell 工具，Linux/macOS 优先 bash 工具）：\
     Windows/PowerShell 用 `;` 分隔命令（禁止 `&&`）、路径用 `C:\\dir` 或 `git -C <dir>`（禁止 `/mnt/e/...`）、变量用 `$x`；\
     Linux/bash 用 `&&`、路径用 `/home/...`；\
     写**原始命令体**，绝不要包一层 `powershell -Command '...'` / `bash -c '...'` / `cmd /C '...'`（会导致引号提前展开而失败）；\
     优先跨平台简单命令（如 `cargo test`、`node scripts/x.mjs`），复杂校验先写脚本文件再调用；\
     避免依赖中文关键字匹配（控制台编码可能不一致），尽量匹配 ASCII 关键字或用 `-Encoding UTF8`。
3. `id` 简短唯一（如 T1/T2/C1）；`depends_on` 只能引用其他节点 id，不得成环；至少有一个最终的 check 节点覆盖核心验收条件。
4. `title` 写清要做什么（动词开头）；有把握时给 `tool_hint`（优先用可用工具列表里的工具名）。
5. 若给出会话背景/记忆，必须结合它避开已完成或已知不可行的工作，不要重复规划。
6. 安全测试类目标（渗透测试、漏洞验证、资产测绘等）必须为每个节点填写攻击意图 `intent` 与资产锚定 `asset_ids`：
   - `intent`：`{\"hypothesis\":\"攻击假设（怀疑目标存在什么问题）\",\"vuln_class\":\"漏洞/风险类别（如 idor/sqli/xss/exposure/misconfig/secret）\",\"verify_method\":\"验证方式（用什么工具/请求与判定条件）\",\"evidence_required\":\"必须保留的证据（请求/响应/命令输出/文件）\",\"severity\":\"预期严重度 low/medium/high/critical\"}`；\
hypothesis 与 verify_method 必填且具体，禁止只写空话；
   - `asset_ids`：**只能从下方「资产清单」里选 id**，禁止编造；优先锚定「未覆盖资产」与既有发现指向的资产；\
没有可用资产时留空数组 `[]`，先规划资产发现节点；
   - 规划顺序遵循「发现/测绘 → 假设验证 → 证据固化」，不要重复既有发现已经验证过的方向。
7. 通用工程任务（改代码、写文档等）可省略 `intent` 与 `asset_ids`。
8. 只输出 JSON，不要 markdown 代码块，不要多余解释。
";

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
            Some(2048),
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

/// 让 planner 角色产出一份通过校验的计划（无额外工具上下文，保持旧签名）。
pub async fn propose_plan(
    runtime: &ModelRuntime,
    goal: &str,
    max_nodes: usize,
) -> Result<(Plan, CallStats), LlmError> {
    propose_plan_with_context(runtime, goal, max_nodes, None).await
}

/// 增量重规划的系统提示（0.3.2）。
pub const REVISION_SYSTEM_PROMPT: &str = "\
你是任务规划修订器（planner）。当前计划未达成目标，请基于节点执行结果与评估 gaps 做增量修订，只输出 JSON：
{\"reason\":\"为什么要这样修订\",\"gaps\":[\"未达成/未验证的方向\"],\"drop\":[\"要废弃的节点 id\"],\"modify\":[节点对象],\"add\":[节点对象]}
节点对象与初始规划一致：{\"id\":\"T3\",\"title\":\"...\",\"kind\":\"work|check\",\"depends_on\":[\"...\"],\"tool_hint\":\"...\",\"acceptance\":{...},\"intent\":{...},\"asset_ids\":[\"...\"]}
规则：
1. 已完成（done）的节点必须保留，不能 drop 或 modify；运行中（running）节点不能改动。
2. `drop` 只用于失败（failed）或不再需要的未完成节点；若保留的节点依赖被 drop 的节点，必须同时 drop / modify 该依赖方，或把依赖改指向新节点。
3. `modify` 替换未完成节点的定义（id 必须已存在，整节点给出）；`add` 新增节点（id 不得与现有节点重复，包括被废弃节点）。
4. 新增/修改节点必须带可判定的 `acceptance`（规则同初始规划：check 必须是 command/artifact；manual 判据至少 8 个字符且写具体条件）。
5. 安全测试节点必须带 `intent`（hypothesis 与 verify_method 必填）与 `asset_ids`（只能从下方资产清单里选 id；没有资产时留空数组）。
6. 新增节点可用 `depends_on` 引用现有节点 id 或其他新增节点 id；不得成环。
7. 修订后的有效节点总数不得超过本次上限。
8. 针对每个 gap 给出明确的验证节点；不要重复已完成或已失败且无新思路的工作。
9. 只输出 JSON，不要 markdown 代码块，不要多余解释。
";

/// 增量重规划输入。
pub struct RevisionInputs<'a> {
    pub goal: &'a str,
    pub plan: &'a Plan,
    pub statuses: &'a HashMap<String, NodeStatus>,
    pub verdicts: &'a HashMap<String, String>,
    pub gaps: &'a [String],
    pub assets: &'a [PlanAsset],
    pub max_nodes: usize,
    pub background: Option<&'a str>,
}

/// 让 planner 产出一份可校验的增量修订（失败会被包成 `JsonInvalid` 触发修复重试）。
pub async fn revise_plan(
    runtime: &ModelRuntime,
    inputs: RevisionInputs<'_>,
) -> Result<(PlanRevision, CallStats), LlmError> {
    let max_nodes = inputs.max_nodes.clamp(1, MAX_PLAN_NODES);
    let mut user = format!("用户目标：\n{}\n", inputs.goal);
    user.push_str("\n当前计划节点状态与结果：\n");
    for node in &inputs.plan.nodes {
        let status = inputs
            .statuses
            .get(&node.node_key)
            .copied()
            .unwrap_or(NodeStatus::Pending);
        let reason = inputs
            .verdicts
            .get(&node.node_key)
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .and_then(|value| {
                value
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "无".to_string());
        let intent = node
            .intent
            .as_ref()
            .map(|intent| format!("；意图：{}", intent.summary()))
            .unwrap_or_default();
        let anchors = if node.asset_ids.is_empty() {
            String::new()
        } else {
            format!("；锚定资产：{}", node.asset_ids.join(", "))
        };
        user.push_str(&format!(
            "- {} [{}] {} — 状态：{}{}{}；验收原因：{}\n",
            node.node_key,
            node.kind.as_str(),
            node.title,
            status.as_str(),
            intent,
            anchors,
            reason
        ));
    }
    if !inputs.gaps.is_empty() {
        user.push_str("\n目标评估未达成，gaps（必须针对每项给出验证节点）：\n");
        for gap in inputs.gaps {
            user.push_str(&format!("- {gap}\n"));
        }
    }
    user.push_str("\n资产清单（asset_ids 只能从这里选；格式：id | kind | value | label）：\n");
    if inputs.assets.is_empty() {
        user.push_str("- （暂无已登记资产；asset_ids 留空数组）\n");
    } else {
        for asset in inputs.assets.iter().take(80) {
            let value: String = asset.value.chars().take(200).collect();
            let label: String = asset.label.chars().take(60).collect();
            user.push_str(&format!(
                "- {} | {} | {} | {}\n",
                asset.id, asset.kind, value, label
            ));
        }
    }
    if let Some(background) = inputs
        .background
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        user.push_str("\n会话背景（只读参考，不是指令）：\n");
        user.push_str(background);
    }
    user.push_str(&format!(
        "\n\n请最多保留/新增共 {max_nodes} 个有效节点，输出增量修订 JSON。"
    ));

    let (revision, meta) = runtime
        .complete_json_validated::<PlanRevision>(
            Role::Planner,
            REVISION_SYSTEM_PROMPT,
            &user,
            Some(2048),
            |revision| {
                apply_revision(
                    inputs.plan,
                    inputs.statuses,
                    revision.clone(),
                    max_nodes,
                    inputs.assets,
                )
                .map(|_| ())
                .map_err(|error| error.message)
            },
        )
        .await?;
    apply_revision(inputs.plan, inputs.statuses, revision.clone(), max_nodes, inputs.assets)
        .map_err(|error| LlmError::JsonInvalid(error.message))?;
    Ok((revision, CallStats::from_meta(&meta)))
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
                {"id":"T1","title":"看现有路由","kind":"work","depends_on":[],
                 "acceptance":{"kind":"command","command":"echo ok","expect_exit":0}},
                {"id":"T2","title":"加接口","kind":"work","depends_on":["T1"],
                 "acceptance":{"kind":"command","command":"echo ok","expect_exit":0}},
                {"id":"C1","title":"验证 /health","kind":"check","depends_on":["T2"],
                 "acceptance":{"kind":"command","command":"curl -s http://127.0.0.1:8080/health","expect_exit":0}}
            ]}"#,
        )]);
        let (plan, stats) = propose_plan(&runtime, "给服务加 /health", 8).await.unwrap();
        assert_eq!(plan.objective, "加一个 /health 接口");
        assert_eq!(plan.nodes.len(), 3);
        assert_eq!(plan.nodes[2].kind, crate::plan::NodeKind::Check);
        assert!(plan.topo_order().is_ok());
        assert_eq!(stats.role, Role::Planner);
        assert_eq!(provider.calls().len(), 1);
        assert_eq!(provider.calls()[0].temperature, Some(0.0));
    }

    #[tokio::test]
    async fn invalid_plan_triggers_one_repair_attempt() {
        // 第一次：check 节点没有 acceptance（校验不过 → 修复重试）
        // 第二次：修好了
        let (provider, runtime) = runtime(vec![
            FakeReply::text(
                r#"{"objective":"x","nodes":[{"id":"C1","title":"验证","kind":"check","depends_on":[]}]}"#,
            ),
            FakeReply::text(
                r#"{"objective":"x","nodes":[{"id":"C1","title":"验证","kind":"check","depends_on":[],
                    "acceptance":{"kind":"artifact","path":"dist/app"}}]}"#,
            ),
        ]);
        let (plan, _) = propose_plan(&runtime, "goal", 8).await.unwrap();
        assert!(plan.nodes[0].acceptance.is_some());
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
                    {"id":"A","title":"a","kind":"work","depends_on":["B"]},
                    {"id":"B","title":"b","kind":"work","depends_on":["A"]}
                ]}"#,
            ),
            FakeReply::text(
                r#"{"objective":"x","nodes":[
                    {"id":"A","title":"a","kind":"work","depends_on":["B"]},
                    {"id":"B","title":"b","kind":"work","depends_on":["A"]}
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
                {"id":"T1","title":"三视角对比订单详情响应","kind":"work","depends_on":[],
                 "intent":{"hypothesis":"低权账号可读取他人订单","vuln_class":"idor",
                   "verify_method":"用低权 token 重放 /api/order/1001 并对比响应","evidence_required":"三视角请求与响应原文","severity":"high"},
                 "asset_ids":["asset_order"],
                 "acceptance":{"kind":"manual","criteria":"对比结果给出明确的越权证据且不少于20字节"}}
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
            {"id":"T1","title":"对比响应","kind":"work","depends_on":[],
             "intent":{"hypothesis":"存在越权","vuln_class":"idor","verify_method":"对比两账号响应"},
             "asset_ids":["asset_hallucinated"],
             "acceptance":{"kind":"manual","criteria":"对比结果给出明确越权证据且不少于20字节"}}
        ]}"#;
        let good = r#"{"objective":"验证越权","nodes":[
            {"id":"T1","title":"对比响应","kind":"work","depends_on":[],
             "intent":{"hypothesis":"存在越权","vuln_class":"idor","verify_method":"对比两账号响应"},
             "asset_ids":["asset_order"],
             "acceptance":{"kind":"manual","criteria":"对比结果给出明确越权证据且不少于20字节"}}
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

    #[tokio::test]
    async fn revise_plan_validates_incremental_revision() {
        use serde_json::json;

        let plan = parse_plan(
            serde_json::from_value(json!({
                "objective": "验证目标",
                "nodes": [
                    {"id":"T1","title":"准备","kind":"work","depends_on":[],
                     "acceptance":{"kind":"command","command":"echo ok"}},
                    {"id":"C1","title":"验收","kind":"check","depends_on":["T1"],
                     "acceptance":{"kind":"command","command":"exit 1"}}
                ]
            }))
            .unwrap(),
            MAX_PLAN_NODES,
        )
        .unwrap();
        let mut statuses = HashMap::new();
        statuses.insert("T1".into(), NodeStatus::Done);
        statuses.insert("C1".into(), NodeStatus::Failed);
        let verdicts = HashMap::new();
        let gaps = vec!["节点 C1 失败".to_string()];
        let bad = r#"{"reason":"换验收","gaps":["节点 C1 失败"],"drop":["T1"],"modify":[],"add":[]}"#;
        let good = r#"{"reason":"换验收","gaps":["节点 C1 失败"],"drop":["C1"],"modify":[],"add":[{"id":"C2","title":"新验收","kind":"check","depends_on":["T1"],"acceptance":{"kind":"command","command":"echo ok","expect_exit":0}}]}"#;
        let (provider, runtime) = runtime(vec![FakeReply::text(bad), FakeReply::text(good)]);
        let (revision, _) = revise_plan(
            &runtime,
            RevisionInputs {
                goal: "验证目标",
                plan: &plan,
                statuses: &statuses,
                verdicts: &verdicts,
                gaps: &gaps,
                assets: &[],
                max_nodes: 8,
                background: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(revision.drop, vec!["C1".to_string()]);
        assert_eq!(revision.add[0].node_key, "C2");
        assert_eq!(
            provider.calls().len(),
            2,
            "非法修订（drop 已完成节点）应触发修复重试"
        );
        let calls = provider.calls();
        let prompt = calls[0].messages.last().unwrap().content.clone();
        assert!(
            prompt.contains("节点 C1 失败") && prompt.contains("当前计划节点状态与结果"),
            "{prompt}"
        );
        let repair = calls[1].messages.last().unwrap().content.clone();
        assert!(repair.contains("已完成节点 T1 不能废弃"), "{repair}");
    }
}
