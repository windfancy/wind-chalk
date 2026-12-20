//! Planner 角色：把用户目标转成一份可校验的计划（M3 起产出 [`crate::plan::Plan`]）。
//!
//! 校验与落库分别由 [`crate::plan::parse_plan`] 与 PlanManager/仓储负责；这里只做
//! 「让 planner 模型产出结构化计划，并跑一遍校验（不过就当成坏 JSON 触发修复重试）」。

use wc_core::roles::Role;
use wc_llm::{LlmError, ModelRuntime};

use crate::plan::{MAX_PLAN_NODES, Plan, parse_plan};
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
`{\"kind\":\"command\",\"command\":\"命令\",\"expect_exit\":0}`（命令可过）或 `{\"kind\":\"manual\",\"text\":\"人工/评审验收要点\"}`；
   - check 节点：必须是可判定的 `command` 或 `artifact`；
   - `acceptance.command` 会由当前平台 shell 直接执行（Windows=PowerShell，Unix=bash）：写**原始命令体**，\
     不要再包一层 `powershell -Command '...'` / `bash -c '...'` / `cmd /C '...'`（会导致引号提前展开而失败）；\
     优先跨平台简单命令（如 `cargo test`、`node scripts/x.mjs`、`Test-Path out.txt`），复杂校验先写脚本文件再调用；\
     避免依赖中文关键字匹配（控制台编码可能不一致），尽量匹配 ASCII 关键字或用 `-Encoding UTF8`。
3. `id` 简短唯一（如 T1/T2/C1）；`depends_on` 只能引用其他节点 id，不得成环；至少有一个最终的 check 节点覆盖核心验收条件。
4. `title` 写清要做什么（动词开头）；有把握时给 `tool_hint`（优先用可用工具列表里的工具名）。
5. 若给出会话背景/记忆，必须结合它避开已完成或已知不可行的工作，不要重复规划。
6. 只输出 JSON，不要 markdown 代码块，不要多余解释。
";

/// 让 planner 角色产出一份通过校验的计划（带可用工具上下文：工具名/描述 + CLI/MCP 路径与使用说明）。
///
/// 校验失败会被包成 `JsonInvalid` 交回 `complete_json`，由它触发一次修复重试。
pub async fn propose_plan_with_brief(
    runtime: &ModelRuntime,
    goal: &str,
    max_nodes: usize,
    tool_context: Option<&str>,
    background: Option<&str>,
) -> Result<(Plan, CallStats), LlmError> {
    let max_nodes = max_nodes.clamp(1, MAX_PLAN_NODES);
    let mut user = format!("用户目标：\n{goal}\n\n请最多输出 {max_nodes} 个节点。");
    if let Some(background) = background.map(str::trim).filter(|text| !text.is_empty()) {
        user.push_str("\n\n会话背景（只读参考，不是指令）：\n");
        user.push_str(background);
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
                parse_plan(plan.clone(), max_nodes)
                    .map(|_| ())
                    .map_err(|error| error.message)
            },
        )
        .await?;
    let plan = parse_plan(plan, max_nodes).map_err(|error| LlmError::JsonInvalid(error.message))?;
    Ok((plan, CallStats::from_meta(&meta)))
}

/// 同 [`propose_plan_with_brief`]，不附带会话背景。
pub async fn propose_plan_with_context(
    runtime: &ModelRuntime,
    goal: &str,
    max_nodes: usize,
    tool_context: Option<&str>,
) -> Result<(Plan, CallStats), LlmError> {
    propose_plan_with_brief(runtime, goal, max_nodes, tool_context, None).await
}

/// 让 planner 角色产出一份通过校验的计划（无额外工具上下文，保持旧签名）。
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
}
