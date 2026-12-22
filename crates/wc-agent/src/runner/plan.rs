//! 由 `runner.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// 每个节点最多尝试几次（失败后带着评估反馈重试）。
pub(super) const MAX_NODE_ATTEMPTS: i64 = 2;

/// 计划运行的进度：节点状态 + 尝试次数 + 可锚定资产（渲染指令时解析资产 id → 值）。
pub(super) struct PlanRunState {
    plan: crate::plan::Plan,
    plan_id: String,
    revision: i64,
    statuses: HashMap<String, NodeStatus>,
    attempts: HashMap<String, i64>,
    verdicts: HashMap<String, String>,
    assets: Vec<crate::plan::PlanAsset>,
    loop_count: i64,
    goal_criteria: Vec<String>,
    scope_snapshot_json: Option<String>,
}

impl PlanRunState {
    fn status_of(&self, key: &str) -> NodeStatus {
        self.statuses
            .get(key)
            .copied()
            .unwrap_or(NodeStatus::Pending)
    }

    /// 下一个要推进的节点：优先恢复上次未跑完的（running → 当 pending 重跑），否则取 ready。
    fn current_node(&self) -> Option<PlanNode> {
        if let Some(node) = self
            .plan
            .nodes
            .iter()
            .find(|node| self.status_of(&node.node_key) == NodeStatus::Running)
        {
            return Some(node.clone());
        }
        self.plan.first_ready(&self.statuses).cloned()
    }

    fn checkpoint_json(&self, turns: usize) -> String {
        let completed: Vec<&str> = self
            .plan
            .nodes
            .iter()
            .filter(|node| self.status_of(&node.node_key) == NodeStatus::Done)
            .map(|node| node.node_key.as_str())
            .collect();
        let current = self.current_node().map(|node| node.node_key);
        json!({
            "plan_id": self.plan_id,
            "revision": self.revision,
            "loop": self.loop_count,
            "completed": completed,
            "current": current,
            "turns": turns,
        })
        .to_string()
    }
}

/// 读取规划上下文（资产 / 未覆盖资产 / 既有发现 / 授权范围），由服务层
/// `ToolEnv::invoke("plan_context")` 提供；返回 `(原始上下文, 可锚定资产, 范围快照 JSON)`。
async fn load_plan_context(
    spec: &RunSpec,
) -> (Option<Value>, Vec<crate::plan::PlanAsset>, Option<String>) {
    let Some(env) = spec.env.clone() else {
        return (None, Vec::new(), None);
    };
    match env.invoke("plan_context", json!({})).await {
        Ok(value) => {
            let assets = value
                .get("assets")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            let id = item.get("id").and_then(Value::as_str)?;
                            Some(crate::plan::PlanAsset {
                                id: id.to_string(),
                                kind: item
                                    .get("kind")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                value: item
                                    .get("value")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                label: item
                                    .get("label")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let snapshot = value.get("scope_entries").and_then(Value::as_array).map(|entries| {
                let entries: Vec<String> = entries
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                let mode = value
                    .get("scope_mode")
                    .and_then(Value::as_str)
                    .unwrap_or("approval");
                json!({"entries": entries, "mode": mode}).to_string()
            });
            (Some(value), assets, snapshot)
        }
        Err(error) => {
            tracing::warn!(%error, "读取规划上下文失败，按无资产上下文规划");
            (None, Vec::new(), None)
        }
    }
}

/// 把规划上下文压成 planner 的只读背景文本（授权范围 / 覆盖度 / 资产与事实 / 未覆盖资产 / 既有发现）。
fn render_plan_context_background(context: &Value) -> String {
    let mut out = String::new();
    if let Some(entries) = context.get("scope_entries").and_then(Value::as_array) {
        let entries: Vec<&str> = entries.iter().filter_map(Value::as_str).collect();
        if entries.is_empty() {
            out.push_str("授权范围（target_scope）：未配置（不限制，但仍须遵守授权边界）\n");
        } else {
            out.push_str(&format!(
                "授权范围（target_scope）：{}\n",
                entries.join("、")
            ));
        }
    }
    if let Some(coverage) = context.get("coverage") {
        out.push_str(&format!(
            "覆盖度：资产 {} 条，已覆盖 {}，未覆盖 {}\n",
            coverage["assets_total"].as_u64().unwrap_or(0),
            coverage["covered"].as_u64().unwrap_or(0),
            coverage["uncovered"].as_u64().unwrap_or(0),
        ));
    }
    if let Some(assets) = context.get("assets").and_then(Value::as_array)
        && !assets.is_empty()
    {
        out.push_str("资产（含指纹事实；asset_ids 锚定时使用 id）：\n");
        for asset in assets.iter().take(40) {
            let id = asset["id"].as_str().unwrap_or("");
            let kind = asset["kind"].as_str().unwrap_or("");
            let value = asset["value"].as_str().unwrap_or("");
            let label = asset["label"].as_str().unwrap_or("");
            let facts: Vec<String> = asset["facts"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .take(4)
                        .filter_map(|fact| {
                            Some(format!(
                                "{}={}",
                                fact["fact_type"].as_str()?,
                                fact["value"].as_str()?
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let fact_text = if facts.is_empty() {
                String::new()
            } else {
                format!("；事实：{}", facts.join(", "))
            };
            out.push_str(&format!("- {id} | {kind} | {value} | {label}{fact_text}\n"));
        }
    }
    if let Some(uncovered) = context.get("uncovered_assets").and_then(Value::as_array)
        && !uncovered.is_empty()
    {
        out.push_str("未覆盖资产（优先安排验证）：\n");
        for asset in uncovered.iter().take(20) {
            out.push_str(&format!(
                "- {} | {} | {}\n",
                asset["id"].as_str().unwrap_or(""),
                asset["kind"].as_str().unwrap_or(""),
                asset["value"].as_str().unwrap_or("")
            ));
        }
    }
    if let Some(findings) = context.get("findings").and_then(Value::as_array)
        && !findings.is_empty()
    {
        out.push_str("既有发现（避免重复验证；可围绕其深化）：\n");
        for finding in findings.iter().take(10) {
            let content: String = finding["content"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(160)
                .collect();
            out.push_str(&format!(
                "- {} [{}] {}\n",
                finding["id"].as_str().unwrap_or(""),
                finding["kind"].as_str().unwrap_or(""),
                content
            ));
        }
    }
    out.trim_end().to_string()
}

/// 资产图例（写入 system prompt `[资产清单]`，供执行器把锚定 id 还原为具体目标）。
fn render_asset_legend(assets: &[crate::plan::PlanAsset]) -> String {
    assets
        .iter()
        .take(80)
        .map(|asset| {
            format!(
                "- {} | {} | {} | {}",
                asset.id, asset.kind, asset.value, asset.label
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 计划 + 资产图例（写进 system prompt 的 `[计划]` 段）。
fn plan_system_block(plan: &crate::plan::Plan, assets: &[crate::plan::PlanAsset]) -> String {
    let mut text = render_plan(plan);
    if !assets.is_empty() {
        text.push_str("\n\n[资产清单]\n");
        text.push_str(&render_asset_legend(assets));
    }
    text
}

/// 把运行中的计划状态压成落库形态（保留节点状态 / 判定 / 尝试次数；用于初始保存与重规划）。
fn build_save_plan(spec: &RunSpec, state: &PlanRunState, status: &str) -> SavePlan {
    SavePlan {
        id: state.plan_id.clone(),
        session_id: spec.session_id.clone(),
        run_id: spec.run_id.clone(),
        objective: state.plan.objective.clone(),
        revision: state.revision,
        status: status.to_string(),
        analysis: state.plan.analysis.clone(),
        scope_snapshot_json: state.scope_snapshot_json.clone(),
        goal_status: Some("pending".to_string()),
        loop_count: state.loop_count,
        goal_criteria_json: serde_json::to_string(&state.goal_criteria).ok(),
        nodes: state
            .plan
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| SavePlanNode {
                node_key: node.node_key.clone(),
                title: node.title.clone(),
                kind: node.kind.as_str().to_string(),
                status: state.status_of(&node.node_key).as_str().to_string(),
                depends_on: node.depends_on.clone(),
                tool_hint: node.tool_hint.clone(),
                acceptance_json: node
                    .acceptance
                    .as_ref()
                    .and_then(|acceptance| serde_json::to_string(acceptance).ok()),
                intent_json: node
                    .intent
                    .as_ref()
                    .and_then(|intent| serde_json::to_string(intent).ok()),
                asset_ids: node.asset_ids.clone(),
                verdict_json: state.verdicts.get(&node.node_key).cloned(),
                attempts: state.attempts.get(&node.node_key).copied().unwrap_or(0),
                position: index as i64,
            })
            .collect(),
    }
}

/// 生成计划或从检查点恢复；返回 `None` 表示走无计划的普通对话路径。
#[allow(clippy::ptr_arg)]
pub(super) async fn setup_plan(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
) -> Option<PlanRunState> {
    if let Some(plan_id) = spec.resume_plan_id.clone() {
        match spec.store.load_plan(&plan_id).await {
            Ok(Some(saved)) => {
                let (_context, assets, _snapshot) = load_plan_context(spec).await;
                let mut nodes = Vec::new();
                for node in &saved.nodes {
                    let kind = NodeKind::parse(&node.kind).unwrap_or(NodeKind::Work);
                    let acceptance = node
                        .acceptance_json
                        .as_deref()
                        .and_then(|text| serde_json::from_str::<Acceptance>(text).ok());
                    let intent = node
                        .intent_json
                        .as_deref()
                        .and_then(|text| serde_json::from_str::<crate::plan::AttackIntent>(text).ok());
                    nodes.push(PlanNode {
                        node_key: node.node_key.clone(),
                        title: node.title.clone(),
                        kind,
                        depends_on: node.depends_on.clone(),
                        tool_hint: node.tool_hint.clone(),
                        acceptance,
                        intent,
                        asset_ids: node.asset_ids.clone(),
                    });
                }
                let plan = crate::plan::parse_plan(
                    crate::plan::Plan {
                        objective: saved.objective.clone(),
                        analysis: saved.analysis.clone(),
                        nodes,
                    },
                    crate::plan::MAX_PLAN_NODES,
                )
                .ok()?;
                let statuses: HashMap<String, NodeStatus> = saved
                    .nodes
                    .iter()
                    .map(|node| {
                        let status = NodeStatus::parse(&node.status).unwrap_or(NodeStatus::Pending);
                        // 上次被中断时正在跑的节点要重跑（已完成的不重放）。
                        let status = if status == NodeStatus::Running {
                            NodeStatus::Pending
                        } else {
                            status
                        };
                        (node.node_key.clone(), status)
                    })
                    .collect();
                let attempts: HashMap<String, i64> = saved
                    .nodes
                    .iter()
                    .map(|node| (node.node_key.clone(), node.attempts))
                    .collect();
                let verdicts: HashMap<String, String> = saved
                    .nodes
                    .iter()
                    .filter_map(|node| {
                        node.verdict_json
                            .as_ref()
                            .map(|verdict| (node.node_key.clone(), verdict.clone()))
                    })
                    .collect();
                let goal_criteria: Vec<String> = saved
                    .goal_criteria_json
                    .as_deref()
                    .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
                    .filter(|items| !items.is_empty())
                    .unwrap_or_else(|| crate::plan::goal_criteria(&plan));
                let done = statuses
                    .values()
                    .filter(|status| **status == NodeStatus::Done)
                    .count();
                if let Some(snapshot) = saved.scope_snapshot_json.as_deref() {
                    tracing::info!(
                        session = %spec.session_id,
                        plan = %saved.id,
                        scope_snapshot = snapshot,
                        "从检查点恢复计划（含规划时授权范围快照）"
                    );
                }
                publish(
                    spec,
                    Channel::System,
                    "notice",
                    "plan_manager",
                    json!({
                        "code": "resume_from_checkpoint",
                        "text": format!("从检查点恢复计划 {}（已完成 {done} 个节点，不重放）", saved.id),
                        "level": "info",
                    }),
                );
                if let Some(system) = messages.first_mut() {
                    system.content.push_str(&format!(
                        "\n\n[计划]\n{}",
                        plan_system_block(&plan, &assets)
                    ));
                }
                return Some(PlanRunState {
                    plan,
                    plan_id: saved.id,
                    revision: saved.revision,
                    statuses,
                    attempts,
                    verdicts,
                    assets,
                    loop_count: saved.loop_count,
                    goal_criteria,
                    scope_snapshot_json: saved.scope_snapshot_json,
                });
            }
            Ok(None) => {
                publish(
                    spec,
                    Channel::System,
                    "notice",
                    "plan_manager",
                    json!({
                        "code": "resume_plan_missing",
                        "text": format!("找不到计划 {plan_id}，本次运行不生成计划"),
                        "level": "warn",
                    }),
                );
                return None;
            }
            Err(error) => {
                tracing::warn!(%error, "读取计划失败");
                return None;
            }
        }
    }

    if !spec.enable_planning {
        return None;
    }
    let roles = spec.roles.clone()?;
    if !roles.has_role(AgentRole::Planner) {
        return None;
    }
    let goal = messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)
        .map(|message| message.content.clone())
        .unwrap_or_default();
    if goal.trim().is_empty() {
        return None;
    }

    // 给 planner 的会话背景：记忆摘要（若有）+ 最近几轮对话（截短），避免把整段历史塞给 planner
    let mut background = String::new();
    if let Some(system) = messages.first()
        && let Some(start) = system.content.find("## 记忆（")
    {
        let rest = &system.content[start..];
        let end = rest[3..]
            .find("\n## ")
            .map(|index| index + 3)
            .unwrap_or(rest.len());
        let block: String = rest[..end].chars().take(1200).collect();
        background.push_str(block.trim_end());
        background.push('\n');
    }
    if let Some(last_user) = messages
        .iter()
        .rposition(|message| message.role == Role::User)
    {
        let mut recent: Vec<&ChatMessage> = messages[..last_user]
            .iter()
            .filter(|message| message.role != Role::System)
            .collect();
        if recent.len() > 4 {
            recent = recent[recent.len() - 4..].to_vec();
        }
        if !recent.is_empty() {
            background.push_str("最近对话：\n");
            for message in recent {
                let label = match message.role {
                    Role::Assistant => "助手",
                    Role::User => "用户",
                    Role::Tool => "工具",
                    _ => "其他",
                };
                let text: String = message
                    .content
                    .replace('\n', " ")
                    .chars()
                    .take(400)
                    .collect();
                background.push_str(&format!("- {label}: {text}\n"));
            }
        }
    }
    // 规划上下文：资产 / 未覆盖资产 / 既有发现 / 授权范围（服务层按当前 TargetScope 过滤后提供）
    let (plan_context, assets, scope_snapshot) = load_plan_context(spec).await;
    if let Some(context) = &plan_context {
        let context_text = render_plan_context_background(context);
        if !context_text.is_empty() {
            background.push_str(&context_text);
            background.push('\n');
        }
    }
    let background = (!background.trim().is_empty()).then_some(background);

    // 给 planner 的工具上下文：已启用工具（仅名称，说明与 schema 以工具定义为准）与 CLI/MCP 工具的使用说明
    let mut tool_context = String::new();
    for (name, _, _) in spec.tools.spec_tuples() {
        tool_context.push_str(&format!("- {name}\n"));
    }
    let manifest_text = prompt::render_tool_manifest(&spec.tool_manifest);
    if !manifest_text.is_empty() {
        tool_context.push_str(&manifest_text);
        tool_context.push('\n');
    }
    if spec.board_tools {
        tool_context.push_str(
            "- task_board_list / task_board_create / task_board_update / board_finding_add：任务白板与数据共享（只读看板）工具\n",
        );
    }
    let tool_context = (!tool_context.trim().is_empty()).then_some(tool_context);

    match crate::planner::propose_plan_with_brief(
        &roles,
        &goal,
        spec.max_plan_nodes,
        tool_context.as_deref(),
        background.as_deref(),
        &assets,
    )
    .await
    {
        Ok((plan, stats)) => {
            record_call(spec, &stats, None).await;
            let plan_id = wc_core::ids::new_id("p");
            let goal_criteria = crate::plan::goal_criteria(&plan);
            let state = PlanRunState {
                plan,
                plan_id,
                revision: 0,
                statuses: HashMap::new(),
                attempts: HashMap::new(),
                verdicts: HashMap::new(),
                assets,
                loop_count: 0,
                goal_criteria,
                scope_snapshot_json: scope_snapshot,
            };
            let save = build_save_plan(spec, &state, "active");
            if let Err(error) = spec.store.save_plan(save).await {
                tracing::warn!(%error, "保存计划失败");
            }
            publish(
                spec,
                Channel::Plan,
                "revised",
                "plan_manager",
                json!({
                    "revision": 0,
                    "plan_id": state.plan_id,
                    "objective": state.plan.objective,
                    "analysis": state.plan.analysis,
                    "scope_snapshot": state.scope_snapshot_json,
                    "nodes": state.plan.nodes,
                }),
            );
            for node in &state.plan.nodes {
                publish(
                    spec,
                    Channel::Plan,
                    "task.created",
                    "plan_manager",
                    json!({
                        "task_id": node.node_key,
                        "title": node.title,
                        "kind": node.kind.as_str(),
                        "depends_on": node.depends_on,
                        "tool_hint": node.tool_hint,
                        "acceptance": node.acceptance,
                        "intent": node.intent,
                        "asset_ids": node.asset_ids,
                    }),
                );
            }
            // 计划节点同步到任务白板（任务下发 / 状态 / 验收跟踪）
            if spec.board_tools {
                for (index, node) in state.plan.nodes.iter().enumerate() {
                    let acceptance_json = node
                        .acceptance
                        .as_ref()
                        .and_then(|acceptance| serde_json::to_string(acceptance).ok());
                    let description = match (&node.intent, &node.tool_hint) {
                        (Some(intent), Some(hint)) => {
                            Some(format!("{}；建议工具：{hint}", intent.summary()))
                        }
                        (Some(intent), None) => Some(intent.summary()),
                        (None, hint) => hint.clone(),
                    };
                    let owner = match node.kind {
                        NodeKind::Work => "executor",
                        NodeKind::Check => "judge",
                    };
                    let _ = spec
                        .store
                        .board_sync_plan_task(
                            &spec.root_session_id,
                            Some(&spec.run_id),
                            &node.node_key,
                            &node.title,
                            description.as_deref(),
                            acceptance_json.as_deref(),
                            Some(owner),
                            index as i64,
                        )
                        .await;
                }
            }
            tracing::info!(
                session = %spec.session_id,
                run = %spec.run_id,
                nodes = state.plan.nodes.len(),
                "规划器已产出任务分解"
            );
            if let Some(system) = messages.first_mut() {
                system.content.push_str(&format!(
                    "\n\n[计划]\n{}",
                    plan_system_block(&state.plan, &state.assets)
                ));
            }
            Some(state)
        }
        Err(error) => {
            tracing::warn!(%error, "planner 生成计划失败，退回无计划运行");
            publish(
                spec,
                Channel::System,
                "notice",
                "plan_manager",
                json!({
                    "code": "planner_failed",
                    "text": truncate_text(&error.summary(), 200),
                    "level": "warn",
                }),
            );
            None
        }
    }
}

/// 计划概览文本（写进 system prompt）。
pub(super) fn render_plan(plan: &crate::plan::Plan) -> String {
    let mut out = format!("目标：{}\n", plan.objective);
    if let Some(analysis) = &plan.analysis
        && !analysis.trim().is_empty()
    {
        out.push_str(&format!("分析：{}\n", analysis.trim()));
    }
    for node in &plan.nodes {
        out.push_str(&format!(
            "- {} [{}] {}（验收：{}）",
            node.node_key,
            node.kind.as_str(),
            node.title,
            node.acceptance
                .as_ref()
                .map(|acceptance| acceptance.summary())
                .unwrap_or_else(|| "无".to_string())
        ));
        if !node.depends_on.is_empty() {
            out.push_str(&format!("，依赖 {}", node.depends_on.join(",")));
        }
        out.push('\n');
        if let Some(intent) = &node.intent {
            out.push_str(&format!("  意图：{}\n", intent.summary()));
        }
        if !node.asset_ids.is_empty() {
            out.push_str(&format!("  锚定资产：{}\n", node.asset_ids.join(", ")));
        }
    }
    out.trim_end().to_string()
}

/// 单个节点的指令文本（发通道 + 注入上下文）：带攻击意图与锚定资产（id → 具体值）。
pub(super) fn render_instruction(
    node: &PlanNode,
    assets: &[crate::plan::PlanAsset],
) -> String {
    let mut out = format!("[当前任务 {}] {}", node.node_key, node.title);
    if let Some(intent) = &node.intent {
        out.push_str(&format!("\n攻击意图：{}", intent.summary()));
    }
    if !node.asset_ids.is_empty() {
        let anchors: Vec<String> = node
            .asset_ids
            .iter()
            .map(|id| match assets.iter().find(|asset| &asset.id == id) {
                Some(asset) => format!("{}（{} {}）", asset.id, asset.kind, asset.value),
                None => id.clone(),
            })
            .collect();
        out.push_str(&format!("\n锚定资产：{}", anchors.join("、")));
    }
    if let Some(hint) = &node.tool_hint
        && !hint.trim().is_empty()
    {
        out.push_str(&format!("\n建议工具：{hint}"));
    }
    if let Some(acceptance) = &node.acceptance {
        out.push_str(&format!("\n验收方式：{}", acceptance.summary()));
    }
    out.push_str("\n完成后不要再调用工具，直接用一段话说明你做了什么、结果如何。");
    out
}

/// 带计划的运行：按节点推进 + 验收 + 检查点。
pub(super) async fn execute_plan(
    spec: RunSpec,
    mut messages: Vec<ChatMessage>,
    tool_specs: Vec<ToolSpec>,
    mut state: PlanRunState,
    started: Instant,
) -> RunOutcome {
    let mut total_usage = Usage::default();
    let mut turns = 0usize;
    let mut steps = 0usize;
    let max_steps = spec.budget.max_turns.max(1);
    let mut plan_wrap_up_sent = false;
    // subagents.auto：已派发给子代理但尚未轮到验收的节点（node_key -> subagent_id）
    let mut prefetched: HashMap<String, String> = HashMap::new();
    let mut prefetch_attempted: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    loop {
        if spec.cancel.is_cancelled() {
            return finalize(&spec, "cancelled", None, turns, total_usage, started).await;
        }
        if run_timeout_reached(&spec, started) {
            return finalize_run_timeout(&spec, turns, total_usage, started).await;
        }
        let spent = spec.prior_spent_tokens + total_usage.total();
        if spec.budget.tokens_exhausted(spent) {
            publish(
                &spec,
                Channel::System,
                "notice",
                "run_manager",
                json!({
                    "code": "budget_exhausted",
                    "text": format!("token 预算耗尽（已用 {spent} / 上限 {}）", spec.budget.max_tokens),
                    "level": "warn",
                }),
            );
            return finalize(
                &spec,
                "budget_exhausted",
                Some("预算耗尽".into()),
                turns,
                total_usage,
                started,
            )
            .await;
        }
        if !plan_wrap_up_sent && spec.budget.in_wrap_up(steps) {
            plan_wrap_up_sent = true;
            messages.push(ChatMessage::user(
                "预算即将耗尽：请停止探索，直接给出当前结论与未完成的事项。",
            ));
        }
        if steps >= max_steps {
            publish(
                &spec,
                Channel::System,
                "notice",
                "run_manager",
                json!({
                    "code": "budget_exhausted",
                    "text": format!("轮次预算耗尽（上限 {}）", spec.budget.max_turns),
                    "level": "warn",
                }),
            );
            return finalize(
                &spec,
                "budget_exhausted",
                Some(format!("达到最大轮次上限（{max_steps} 轮）")),
                turns,
                total_usage,
                started,
            )
            .await;
        }
        // 自动并发派发：把当前已就绪（依赖全完成）的 work 节点先交给子代理并行执行；
        // 轮到该节点时在下面 wait 子代理结果再走验收（不阻塞其他节点派发）。
        if spec.auto_subagents
            && let Some(handler) = spec.subagent_handler.clone()
        {
            let ready: Vec<PlanNode> = state
                .plan
                .nodes
                .iter()
                .filter(|candidate| {
                    candidate.kind == NodeKind::Work
                        && state.status_of(&candidate.node_key) == NodeStatus::Pending
                        && !prefetched.contains_key(&candidate.node_key)
                        && candidate
                            .depends_on
                            .iter()
                            .all(|dep| state.status_of(dep) == NodeStatus::Done)
                })
                .cloned()
                .collect();
            for ready_node in ready {
                let attempt = state
                    .attempts
                    .get(&ready_node.node_key)
                    .copied()
                    .unwrap_or(0);
                let attempt_key = format!("{}:{attempt}", ready_node.node_key);
                if !prefetch_attempted.insert(attempt_key) {
                    continue;
                }
                let request = crate::subagents::SubagentSpawnRequest {
                    node_key: Some(ready_node.node_key.clone()),
                    task_id: None,
                    title: ready_node.title.clone(),
                    instruction: render_instruction(&ready_node, &state.assets),
                    acceptance: ready_node
                        .acceptance
                        .as_ref()
                        .map(|acceptance| acceptance.summary()),
                    role: None,
                    max_turns: None,
                };
                match handler.spawn(request).await {
                    Ok(result) if !result.id.is_empty() => {
                        tracing::info!(
                            session = %spec.session_id,
                            run = %spec.run_id,
                            node = %ready_node.node_key,
                            subagent = %result.id,
                            "已派发子代理并发执行计划节点"
                        );
                        prefetched.insert(ready_node.node_key.clone(), result.id);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(
                            session = %spec.session_id,
                            node = %ready_node.node_key,
                            %error,
                            "自动派发子代理失败，节点将由父代理本地执行"
                        );
                    }
                }
            }
        }
        steps += 1;

        let Some(node) = state.current_node() else {
            // ---- goal 级评估（确定性优先；未达成时允许 judge 判定并给出 gaps）----
            let (plan_context, fresh_assets, _snapshot) = load_plan_context(&spec).await;
            if !fresh_assets.is_empty() {
                state.assets = fresh_assets;
            }
            let uncovered: Vec<String> = plan_context
                .as_ref()
                .and_then(|context| context.get("uncovered_assets"))
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .take(20)
                        .map(|asset| {
                            format!(
                                "{} | {} | {}",
                                asset["id"].as_str().unwrap_or(""),
                                asset["kind"].as_str().unwrap_or(""),
                                asset["value"].as_str().unwrap_or("")
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let findings_lines: Vec<String> = plan_context
                .as_ref()
                .and_then(|context| context.get("findings"))
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .take(10)
                        .map(|finding| {
                            let content: String = finding["content"]
                                .as_str()
                                .unwrap_or("")
                                .chars()
                                .take(200)
                                .collect();
                            format!(
                                "{} [{}] {}",
                                finding["id"].as_str().unwrap_or(""),
                                finding["kind"].as_str().unwrap_or(""),
                                content
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let existing_evidence = spec
                .store
                .evidence_for_run(&spec.run_id)
                .await
                .unwrap_or_default();
            let roles = spec.roles.clone();
            let allow_judge = spec.goal_eval_enabled && spec.max_plan_loops > 0;
            let (goal_verdict, goal_stats) = crate::evaluate::evaluate_goal(
                &crate::evaluate::GoalEvalContext {
                    goal: &state.plan.objective,
                    plan: &state.plan,
                    statuses: &state.statuses,
                    verdicts: &state.verdicts,
                    criteria: &state.goal_criteria,
                    existing_evidence: &existing_evidence,
                    uncovered_assets: &uncovered,
                    findings: &findings_lines,
                    runtime: roles.as_ref(),
                    allow_judge,
                },
            )
            .await;
            if let Some(stats) = &goal_stats {
                record_call(&spec, stats, None).await;
            }
            if goal_verdict.met {
                let _ = spec
                    .store
                    .set_plan_status(&state.plan_id, "done", state.revision)
                    .await;
                let _ = spec
                    .store
                    .set_plan_goal(&state.plan_id, "met", state.loop_count)
                    .await;
                let criteria_checked = state
                    .plan
                    .nodes
                    .iter()
                    .filter(|node| state.status_of(&node.node_key) != NodeStatus::Superseded)
                    .count();
                publish(
                    &spec,
                    Channel::Eval,
                    "goal.outcome",
                    "evaluation_manager",
                    json!({
                        "outcome": "met",
                        "source": goal_verdict.source,
                        "reason": goal_verdict.reason,
                        "evidence_refs": goal_verdict.evidence_refs,
                        "criteria_checked": criteria_checked,
                        "loops": state.loop_count,
                    }),
                );
                return finalize(&spec, "completed", None, turns, total_usage, started).await;
            }
            let planner_available = spec.enable_planning
                && roles
                    .as_ref()
                    .is_some_and(|runtime| runtime.has_role(AgentRole::Planner));
            if state.loop_count < spec.max_plan_loops as i64 && planner_available {
                // 把 gaps 发成评估反馈（驱动重规划；无重规划额度时保持旧行为不发）
                publish(
                    &spec,
                    Channel::Eval,
                    "feedback",
                    "evaluation_manager",
                    json!({
                        "target": "goal",
                        "text": format!(
                            "目标未达成（{}）：{}",
                            goal_verdict.source,
                            if goal_verdict.gaps.is_empty() {
                                goal_verdict.reason.clone()
                            } else {
                                goal_verdict.gaps.join("；")
                            }
                        ),
                    }),
                );
                let runtime = roles.clone().unwrap();
                let context_text = plan_context
                    .as_ref()
                    .map(render_plan_context_background)
                    .unwrap_or_default();
                let background = (!context_text.trim().is_empty()).then_some(context_text.as_str());
                match crate::planner::revise_plan(
                    &runtime,
                    crate::planner::RevisionInputs {
                        goal: &state.plan.objective,
                        plan: &state.plan,
                        statuses: &state.statuses,
                        verdicts: &state.verdicts,
                        gaps: &goal_verdict.gaps,
                        assets: &state.assets,
                        max_nodes: spec.max_plan_nodes,
                        background,
                    },
                )
                .await
                {
                    Ok((revision, stats)) => {
                        record_call(&spec, &stats, None).await;
                        match crate::plan::apply_revision(
                            &state.plan,
                            &state.statuses,
                            revision.clone(),
                            spec.max_plan_nodes,
                            &state.assets,
                        ) {
                            Ok(applied) => {
                                state.plan = applied.plan;
                                state.loop_count += 1;
                                state.revision += 1;
                                for key in &applied.dropped {
                                    state
                                        .statuses
                                        .insert(key.clone(), NodeStatus::Superseded);
                                    let _ = spec
                                        .store
                                        .set_node_status(&state.plan_id, key, "superseded", None, None)
                                        .await;
                                    publish(
                                        &spec,
                                        Channel::Plan,
                                        "task.status",
                                        "plan_manager",
                                        json!({
                                            "task_id": key,
                                            "status": "superseded",
                                            "reason": "replanned",
                                        }),
                                    );
                                    if spec.board_tools {
                                        let _ = spec
                                            .store
                                            .board_set_task_status_by_node(
                                                &spec.root_session_id,
                                                key,
                                                "rejected",
                                                None,
                                                Some("重规划废弃（已由新计划替代）"),
                                            )
                                            .await;
                                    }
                                }
                                for key in &applied.modified {
                                    state
                                        .statuses
                                        .insert(key.clone(), NodeStatus::Pending);
                                    state.attempts.insert(key.clone(), 0);
                                    state.verdicts.remove(key);
                                    publish(
                                        &spec,
                                        Channel::Plan,
                                        "task.status",
                                        "plan_manager",
                                        json!({
                                            "task_id": key,
                                            "status": "pending",
                                            "reason": "replanned_modify",
                                        }),
                                    );
                                    if spec.board_tools {
                                        let _ = spec
                                            .store
                                            .board_set_task_status_by_node(
                                                &spec.root_session_id,
                                                key,
                                                "pending",
                                                None,
                                                Some("重规划修改，重新执行"),
                                            )
                                            .await;
                                    }
                                }
                                for key in &applied.added {
                                    state
                                        .statuses
                                        .insert(key.clone(), NodeStatus::Pending);
                                    state.attempts.insert(key.clone(), 0);
                                }
                                state.goal_criteria = crate::plan::goal_criteria(&state.plan);
                                let save = build_save_plan(&spec, &state, "active");
                                if let Err(error) = spec.store.save_plan(save).await {
                                    tracing::warn!(%error, "保存重规划后的计划失败");
                                }
                                let gaps = applied.gaps.clone();
                                let changes = json!({
                                    "added": applied.added,
                                    "dropped": applied.dropped,
                                    "modified": applied.modified,
                                });
                                if let Err(error) = spec
                                    .store
                                    .add_plan_revision(crate::SavePlanRevision {
                                        plan_id: state.plan_id.clone(),
                                        revision: state.revision,
                                        loop_count: state.loop_count,
                                        reason: revision.reason.trim().to_string(),
                                        gaps: gaps.clone(),
                                        changes_json: Some(changes.to_string()),
                                    })
                                    .await
                                {
                                    tracing::warn!(%error, "记录计划修订失败");
                                }
                                publish(
                                    &spec,
                                    Channel::Plan,
                                    "revised",
                                    "plan_manager",
                                    json!({
                                        "revision": state.revision,
                                        "plan_id": state.plan_id,
                                        "objective": state.plan.objective,
                                        "reason": revision.reason,
                                        "gaps": gaps,
                                        "changes": changes,
                                        "scope_snapshot": state.scope_snapshot_json,
                                        "nodes": state.plan.nodes,
                                    }),
                                );
                                for added in state
                                    .plan
                                    .nodes
                                    .iter()
                                    .filter(|candidate| applied.added.contains(&candidate.node_key))
                                {
                                    publish(
                                        &spec,
                                        Channel::Plan,
                                        "task.created",
                                        "plan_manager",
                                        json!({
                                            "task_id": added.node_key,
                                            "title": added.title,
                                            "kind": added.kind.as_str(),
                                            "depends_on": added.depends_on,
                                            "tool_hint": added.tool_hint,
                                            "acceptance": added.acceptance,
                                            "intent": added.intent,
                                            "asset_ids": added.asset_ids,
                                            "revision": state.revision,
                                        }),
                                    );
                                }
                                if spec.board_tools {
                                    for (index, node) in state.plan.nodes.iter().enumerate() {
                                        if !applied.added.contains(&node.node_key)
                                            && !applied.modified.contains(&node.node_key)
                                        {
                                            continue;
                                        }
                                        let acceptance_json = node
                                            .acceptance
                                            .as_ref()
                                            .and_then(|acceptance| serde_json::to_string(acceptance).ok());
                                        let description = match (&node.intent, &node.tool_hint) {
                                            (Some(intent), Some(hint)) => {
                                                Some(format!("{}；建议工具：{hint}", intent.summary()))
                                            }
                                            (Some(intent), None) => Some(intent.summary()),
                                            (None, hint) => hint.clone(),
                                        };
                                        let owner = match node.kind {
                                            NodeKind::Work => "executor",
                                            NodeKind::Check => "judge",
                                        };
                                        let _ = spec
                                            .store
                                            .board_sync_plan_task(
                                                &spec.root_session_id,
                                                Some(&spec.run_id),
                                                &node.node_key,
                                                &node.title,
                                                description.as_deref(),
                                                acceptance_json.as_deref(),
                                                Some(owner),
                                                index as i64,
                                            )
                                            .await;
                                    }
                                }
                                tracing::info!(
                                    session = %spec.session_id,
                                    plan = %state.plan_id,
                                    revision = state.revision,
                                    added = ?applied.added,
                                    dropped = ?applied.dropped,
                                    modified = ?applied.modified,
                                    "已应用增量重规划"
                                );
                                continue;
                            }
                            Err(error) => {
                                tracing::warn!(%error, "重规划结果校验失败");
                                publish(
                                    &spec,
                                    Channel::System,
                                    "notice",
                                    "plan_manager",
                                    json!({
                                        "code": "replan_invalid",
                                        "text": truncate_text(&error.message, 200),
                                        "level": "warn",
                                    }),
                                );
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "增量重规划失败");
                        publish(
                            &spec,
                            Channel::System,
                            "notice",
                            "plan_manager",
                            json!({
                                "code": "replan_failed",
                                "text": truncate_text(&error.summary(), 200),
                                "level": "warn",
                            }),
                        );
                    }
                }
            }
            // 最终未达成（无重规划额度或重规划失败）
            let failed = state.plan.failed_nodes(&state.statuses);
            let _ = spec
                .store
                .set_plan_status(&state.plan_id, "failed", state.revision)
                .await;
            let _ = spec
                .store
                .set_plan_goal(&state.plan_id, "unmet", state.loop_count)
                .await;
            publish(
                &spec,
                Channel::Eval,
                "goal.outcome",
                "evaluation_manager",
                json!({
                    "outcome": "unmet",
                    "source": goal_verdict.source,
                    "reason": goal_verdict.reason,
                    "gaps": goal_verdict.gaps,
                    "failed_nodes": failed,
                    "loops": state.loop_count,
                }),
            );
            let detail = if !goal_verdict.gaps.is_empty() {
                goal_verdict.gaps.join("；")
            } else if !failed.is_empty() {
                format!("计划节点失败: {}", failed.join(","))
            } else {
                goal_verdict.reason.clone()
            };
            return finalize(
                &spec,
                "failed",
                Some(detail),
                turns,
                total_usage,
                started,
            )
            .await;
        };

        // ---- 标记运行中 + 发布指令 ----
        let attempts_now = state.attempts.get(&node.node_key).copied().unwrap_or(0);
        let from_status = state.status_of(&node.node_key);
        state
            .statuses
            .insert(node.node_key.clone(), NodeStatus::Running);
        let _ = spec
            .store
            .set_node_status(
                &state.plan_id,
                &node.node_key,
                "running",
                None,
                Some(attempts_now),
            )
            .await;
        publish(
            &spec,
            Channel::Plan,
            "task.status",
            "plan_manager",
            json!({
                "task_id": node.node_key,
                "status": "running",
                "from": from_status.as_str(),
                "attempt": attempts_now,
            }),
        );
        if spec.board_tools {
            let _ = spec
                .store
                .board_set_task_status_by_node(
                    &spec.root_session_id,
                    &node.node_key,
                    "in_progress",
                    None,
                    None,
                )
                .await;
        }
        tracing::info!(
            session = %spec.session_id,
            run = %spec.run_id,
            node = %node.node_key,
            title = %node.title,
            "开始执行任务节点"
        );
        let instruction = render_instruction(&node, &state.assets);
        publish(
            &spec,
            Channel::Plan,
            "instruction.issued",
            "plan_manager",
            json!({
                "task_id": node.node_key,
                "revision": state.revision,
                "kind": node.kind.as_str(),
                "instruction": instruction,
            }),
        );
        messages.push(ChatMessage::user(instruction));

        // ---- work 节点：让 executor 干活直到它不再调用工具；check 节点直接验收 ----
        let mut node_error: Option<String> = None;
        let mut via_subagent = false;
        if node.kind == NodeKind::Work {
            if let Some(subagent_id) = prefetched.remove(&node.node_key) {
                via_subagent = true;
                if let Some(handler) = spec.subagent_handler.clone() {
                    match handler.wait(&subagent_id).await {
                        Ok(result) => {
                            let summary = result.result_summary.clone().unwrap_or_default();
                            let status = result.status.clone();
                            messages.push(ChatMessage::user(format!(
                                "[子代理执行结果] 节点 {} 已由子代理 {} 执行（status={}）。结果概要：{}",
                                node.node_key, subagent_id, status, summary
                            )));
                            if status != "done" {
                                node_error = Some(format!(
                                    "子代理 {} 执行未成功（{}）：{}",
                                    subagent_id,
                                    status,
                                    result.error.unwrap_or_default()
                                ));
                            }
                        }
                        Err(error) => {
                            node_error = Some(format!("等待子代理 {} 失败：{error}", subagent_id));
                        }
                    }
                } else {
                    node_error = Some("子代理回调不可用".to_string());
                }
            } else {
                match run_node_turns(
                    &spec,
                    &mut messages,
                    &tool_specs,
                    &mut turns,
                    &mut total_usage,
                    max_steps,
                )
                .await
                {
                    NodeTurnOutcome::Stopped => {}
                    NodeTurnOutcome::Cancelled => {
                        return finalize(&spec, "cancelled", None, turns, total_usage, started)
                            .await;
                    }
                    NodeTurnOutcome::Error(message) => {
                        return finalize(
                            &spec,
                            "failed",
                            Some(message),
                            turns,
                            total_usage,
                            started,
                        )
                        .await;
                    }
                    NodeTurnOutcome::Limit => {
                        node_error = Some("节点消耗了过多轮次".to_string());
                    }
                }
            }
        }
        // 0.1.1 A6：执行结果概要 / 执行错误属过程流水，发通道，不进关键情报共享。
        if node.kind == NodeKind::Work && spec.board_tools {
            if let Some(reason) = &node_error {
                board_event(
                    &spec,
                    "execution_error",
                    Some(&node.node_key),
                    format!(
                        "节点 {}「{}」执行出错：{}",
                        node.node_key, node.title, reason
                    ),
                    if via_subagent { "subagent" } else { "executor" },
                );
            } else if !via_subagent {
                let summary = messages
                    .iter()
                    .rev()
                    .filter(|message| {
                        message.role == Role::Assistant && !message.content.trim().is_empty()
                    })
                    .map(|message| truncate_text(message.content.trim(), 600))
                    .next()
                    .unwrap_or_default();
                if !summary.is_empty() {
                    board_event(
                        &spec,
                        "result_summary",
                        Some(&node.node_key),
                        format!(
                            "节点 {}「{}」执行结果概要：{}",
                            node.node_key, node.title, summary
                        ),
                        "executor",
                    );
                }
            }
        }
        if spec.cancel.is_cancelled() {
            return finalize(&spec, "cancelled", None, turns, total_usage, started).await;
        }

        // ---- 验收评估 ----
        let verdict_value = if let Some(reason) = &node_error {
            json!({
                "criterion_id": node.node_key,
                "passed": false,
                "verified": false,
                "source": "deterministic",
                "evidence_refs": [],
                "reason": reason,
            })
        } else if let Some(acceptance) = &node.acceptance {
            let existing = spec
                .store
                .evidence_for_run(&spec.run_id)
                .await
                .unwrap_or_default();
            let criterion_detail = format!(
                "节点标题：{}（{}）{}",
                node.title,
                node.kind.as_str(),
                node.acceptance
                    .as_ref()
                    .map(|acceptance| format!("；验收标准：{}", acceptance.summary()))
                    .unwrap_or_default(),
            );
            let mut ctx = EvalContext::new(
                &node.node_key,
                spec.tools.clone(),
                ToolContext::new(&spec.workdir)
                    .with_timeout(spec.tool_timeout)
                    .with_cancel(spec.cancel.clone())
                    .with_env_opt(spec.env.clone()),
            )
            .with_criterion_detail(criterion_detail)
            .with_evidence(existing.clone());
            if spec.judge_send_evidence_body && !existing.is_empty() {
                // 按 `judge.send_evidence_body` 把证据正文交给 judge（读不到就跳过）。
                let mut bodies = Vec::new();
                for evidence_id in &existing {
                    if let Ok(Some(text)) = spec.store.evidence_content(evidence_id).await {
                        bodies.push((evidence_id.clone(), text));
                    }
                }
                ctx = ctx.with_evidence_bodies(bodies);
            }
            if let Some(roles) = spec.roles.clone() {
                ctx = ctx.with_runtime(roles);
            }
            let outcome = evaluate_acceptance(acceptance, &ctx).await;
            if let Some(stats) = &outcome.stats {
                record_call(&spec, stats, None).await;
            }
            let mut verdict = outcome.verdict.clone();
            if let Some(evidence) = outcome.evidence {
                match spec
                    .store
                    .save_evidence(SaveEvidence {
                        session_id: spec.session_id.clone(),
                        run_id: Some(spec.run_id.clone()),
                        tool_call_id: None,
                        kind: evidence.kind.clone(),
                        bytes: evidence.bytes.clone(),
                        mime: evidence.mime.clone(),
                        meta_json: Some(evidence.meta.to_string()),
                    })
                    .await
                {
                    Ok(saved) => verdict.evidence_refs.push(saved.id),
                    Err(error) => tracing::warn!(%error, "证据落盘失败"),
                }
            }
            let _ = spec
                .store
                .record_evaluation(SaveEvaluation {
                    session_id: spec.session_id.clone(),
                    run_id: Some(spec.run_id.clone()),
                    task_id: Some(node.node_key.clone()),
                    criterion_id: Some(verdict.criterion_id.clone()),
                    passed: verdict.passed,
                    evidence_refs: verdict.evidence_refs.clone(),
                    reason: verdict.reason.clone(),
                    source: verdict.source.as_str().to_string(),
                })
                .await;
            publish(
                &spec,
                Channel::Eval,
                "evaluation.result",
                "evaluation_manager",
                json!({
                    "criterion_id": verdict.criterion_id,
                    "task_id": node.node_key,
                    "passed": verdict.passed,
                    "verified": verdict.verified,
                    "source": verdict.source.as_str(),
                    "evidence_refs": verdict.evidence_refs,
                    "reason": verdict.reason,
                }),
            );
            serde_json::to_value(&verdict).unwrap_or_else(|_| json!({}))
        } else {
            json!({
                "criterion_id": node.node_key,
                "passed": true,
                "verified": true,
                "source": "deterministic",
                "evidence_refs": [],
                "reason": "work 节点无验收定义，按模型结束本轮完成",
            })
        };

        let node_passed = verdict_value["passed"].as_bool().unwrap_or(false)
            && verdict_value["verified"].as_bool().unwrap_or(false);
        let verdict_text = verdict_value.to_string();

        // 关键情报共享：验证器验收结果 / 存在问题 / 产物文档摘要与路径
        if spec.board_tools {
            let source = verdict_value["source"].as_str().unwrap_or("deterministic");
            let reason = verdict_value["reason"].as_str().unwrap_or("");
            let criterion = node
                .acceptance
                .as_ref()
                .map(|acceptance| acceptance.summary())
                .unwrap_or_else(|| "无验收定义".to_string());
            let actor = if source == "judge" {
                "judge"
            } else {
                "verifier"
            };
            board_event(
                &spec,
                "verification",
                Some(&node.node_key),
                format!(
                    "节点 {}「{}」验收{}（{}）：{}；验收标准：{}",
                    node.node_key,
                    node.title,
                    if node_passed { "通过" } else { "未通过" },
                    source,
                    reason,
                    criterion
                ),
                actor,
            );
            if !node_passed {
                board_event(
                    &spec,
                    "problem",
                    Some(&node.node_key),
                    format!(
                        "节点 {}「{}」验收存在问题：{}",
                        node.node_key, node.title, reason
                    ),
                    actor,
                );
            }
            if node_passed && let Some(Acceptance::Artifact { path, .. }) = &node.acceptance {
                let full_path = spec.workdir.join(path);
                let (len, excerpt) = match tokio::fs::read(&full_path).await {
                    Ok(bytes) => {
                        let len = bytes.len();
                        let head = &bytes[..bytes.len().min(400)];
                        let text = String::from_utf8_lossy(head);
                        let excerpt: String =
                            text.replace('\n', " ").trim().chars().take(180).collect();
                        (len, excerpt)
                    }
                    Err(_) => (0, String::new()),
                };
                board_event(
                    &spec,
                    "document",
                    Some(&node.node_key),
                    format!("产物文档 {}（{} 字节）：摘要：{}", path, len, excerpt),
                    "verifier",
                );
            }
        }

        // ---- Plan / Evaluation 两个管理器也各自过一次压缩判定（阈值同源） ----
        if let Some(roles) = spec.roles.clone() {
            let plan_text = format!(
                "目标：{}\n{}",
                state.plan.objective,
                render_plan(&state.plan)
            );
            compact_aux_view(&spec, &roles, ManagerKind::Plan, &plan_text, turns).await;
            let eval_text = format!(
                "验收项：{}；判定：{}；证据：{}",
                node.node_key,
                verdict_value["reason"].as_str().unwrap_or(""),
                verdict_value["evidence_refs"]
                    .as_array()
                    .map(|refs| refs
                        .iter()
                        .filter_map(|value| value.as_str())
                        .collect::<Vec<_>>()
                        .join(", "))
                    .unwrap_or_default()
            );
            compact_aux_view(&spec, &roles, ManagerKind::Evaluation, &eval_text, turns).await;
        }

        if node_passed {
            state
                .verdicts
                .insert(node.node_key.clone(), verdict_text.clone());
            state
                .statuses
                .insert(node.node_key.clone(), NodeStatus::Done);
            let _ = spec
                .store
                .set_node_status(
                    &state.plan_id,
                    &node.node_key,
                    "done",
                    Some(&verdict_text),
                    Some(attempts_now),
                )
                .await;
            publish(
                &spec,
                Channel::Plan,
                "task.status",
                "plan_manager",
                json!({
                    "task_id": node.node_key,
                    "status": "done",
                    "verdict": verdict_value,
                }),
            );
            if spec.board_tools {
                let summary = messages
                    .iter()
                    .rev()
                    .filter(|message| {
                        message.role == Role::Assistant && !message.content.trim().is_empty()
                    })
                    .map(|message| truncate_text(message.content.trim(), 400))
                    .next();
                let note = format!(
                    "验收通过（{}）：{}",
                    verdict_value["source"].as_str().unwrap_or("deterministic"),
                    verdict_value["reason"].as_str().unwrap_or("")
                );
                let _ = spec
                    .store
                    .board_set_task_status_by_node(
                        &spec.root_session_id,
                        &node.node_key,
                        "done",
                        summary.as_deref(),
                        Some(&note),
                    )
                    .await;
                tracing::info!(session = %spec.session_id, node = %node.node_key, "计划节点验收通过");
            }
            let _ = spec
                .store
                .save_checkpoint(&spec.run_id, &state.checkpoint_json(turns))
                .await;
        } else {
            state
                .verdicts
                .insert(node.node_key.clone(), verdict_text.clone());
            let next_attempt = attempts_now + 1;
            state.attempts.insert(node.node_key.clone(), next_attempt);
            if next_attempt < MAX_NODE_ATTEMPTS {
                publish(
                    &spec,
                    Channel::Eval,
                    "feedback",
                    "evaluation_manager",
                    json!({
                        "target": "plan",
                        "ref_task_id": node.node_key,
                        "text": format!(
                            "节点 {} 未通过验收：{}（第 {next_attempt} 次尝试）——请修正后重试",
                            node.node_key,
                            verdict_value["reason"].as_str().unwrap_or("未知原因")
                        ),
                    }),
                );
                state
                    .statuses
                    .insert(node.node_key.clone(), NodeStatus::Pending);
                let _ = spec
                    .store
                    .set_node_status(
                        &state.plan_id,
                        &node.node_key,
                        "pending",
                        Some(&verdict_text),
                        Some(next_attempt),
                    )
                    .await;
                publish(
                    &spec,
                    Channel::Plan,
                    "task.status",
                    "plan_manager",
                    json!({
                        "task_id": node.node_key,
                        "status": "pending",
                        "from": "running",
                        "reason": "evaluation_failed",
                        "attempt": next_attempt,
                    }),
                );
                messages.push(ChatMessage::user(format!(
                    "节点 {} 的验收没有通过：{}。请修正后重新完成该节点。",
                    node.node_key,
                    verdict_value["reason"].as_str().unwrap_or("未知原因")
                )));
                if spec.board_tools {
                    let note = format!(
                        "验收未通过（第 {next_attempt} 次重试）：{}",
                        verdict_value["reason"].as_str().unwrap_or("未知原因")
                    );
                    let _ = spec
                        .store
                        .board_set_task_status_by_node(
                            &spec.root_session_id,
                            &node.node_key,
                            "in_progress",
                            None,
                            Some(&note),
                        )
                        .await;
                }
            } else {
                state
                    .statuses
                    .insert(node.node_key.clone(), NodeStatus::Failed);
                let reason = verdict_value["reason"].as_str().unwrap_or("未知原因");
                tracing::warn!(
                    session = %spec.session_id,
                    node = %node.node_key,
                    reason = %reason,
                    attempt = next_attempt,
                    "计划节点验收失败"
                );
                let _ = spec
                    .store
                    .set_node_status(
                        &state.plan_id,
                        &node.node_key,
                        "failed",
                        Some(&verdict_text),
                        Some(next_attempt),
                    )
                    .await;
                publish(
                    &spec,
                    Channel::Eval,
                    "feedback",
                    "evaluation_manager",
                    json!({
                        "target": "plan",
                        "ref_task_id": node.node_key,
                        "text": format!(
                            "节点 {} 验收未通过（已终止）：{}",
                            node.node_key, reason
                        ),
                    }),
                );
                publish(
                    &spec,
                    Channel::Plan,
                    "task.status",
                    "plan_manager",
                    json!({
                        "task_id": node.node_key,
                        "status": "failed",
                        "verdict": verdict_value,
                    }),
                );
                if spec.board_tools {
                    let note = format!(
                        "验收失败：{}",
                        verdict_value["reason"].as_str().unwrap_or("未知原因")
                    );
                    let _ = spec
                        .store
                        .board_set_task_status_by_node(
                            &spec.root_session_id,
                            &node.node_key,
                            "failed",
                            None,
                            Some(&note),
                        )
                        .await;
                }
                let _ = spec
                    .store
                    .save_checkpoint(&spec.run_id, &state.checkpoint_json(turns))
                    .await;
            }
        }
    }
}

/// 一个工作节点内的模型/工具轮次，直到模型不再调用工具。
pub(super) enum NodeTurnOutcome {
    Stopped,
    Cancelled,
    Error(String),
    Limit,
}

pub(super) async fn run_node_turns(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    tool_specs: &[ToolSpec],
    turns: &mut usize,
    total_usage: &mut Usage,
    max_turns: usize,
) -> NodeTurnOutcome {
    loop {
        if *turns >= max_turns {
            return NodeTurnOutcome::Limit;
        }
        if spec.cancel.is_cancelled() {
            return NodeTurnOutcome::Cancelled;
        }
        let turn = *turns;
        *turns += 1;

        // 上下文压缩（与普通路径同一套配置/阈值；没超阈值时 maybe_compact 自己返回 skipped）
        if let Some(roles) = spec.roles.clone() {
            let system_text = messages
                .first()
                .map(|message| message.content.clone())
                .unwrap_or_default();
            compact_now(
                spec,
                &roles,
                tool_specs,
                messages,
                &system_text,
                false,
                turn,
            )
            .await;
        }

        let mut overflow_retried = false;
        let mut stream = loop {
            let request = ChatRequest {
                model: String::new(),
                messages: crate::context::fold_old_tool_results(
                    messages,
                    spec.keep_recent_tool_results,
                    spec.fold_tool_result_min_chars,
                ),
                tools: tool_specs.to_vec(),
                temperature: None,
                max_output: None,
                thinking: None,
            };
            match spec.provider.stream(request).await {
                Ok(stream) => break stream,
                Err(error) => {
                    if error.code() == ErrorCode::ContextOverflow
                        && !overflow_retried
                        && let Some(roles) = spec.roles.clone()
                    {
                        overflow_retried = true;
                        let system_text = messages
                            .first()
                            .map(|message| message.content.clone())
                            .unwrap_or_default();
                        compact_now(spec, &roles, tool_specs, messages, &system_text, true, turn)
                            .await;
                        continue;
                    }
                    publish_error(spec, &error, "provider");
                    return NodeTurnOutcome::Error(error.summary());
                }
            }
        };

        let mut text = String::new();
        let mut accumulator = ToolCallAccumulator::new();
        let mut turn_usage = Usage::default();
        let mut stream_error: Option<wc_llm::LlmError> = None;

        loop {
            let next = tokio::select! {
                _ = spec.cancel.cancelled() => {
                    drop(stream);
                    return NodeTurnOutcome::Cancelled;
                }
                next = stream.next() => next,
            };
            match next {
                None => break,
                Some(Err(error)) => {
                    stream_error = Some(error);
                    break;
                }
                Some(Ok(event)) => match event {
                    AssistantEvent::TextDelta(delta) => {
                        text.push_str(&delta);
                        spec.deltas.publish(DeltaEvent::new(
                            &spec.session_id,
                            &spec.run_id,
                            turn,
                            DeltaKind::Text,
                            delta,
                        ));
                    }
                    AssistantEvent::ThinkingDelta(delta) => {
                        spec.deltas.publish(DeltaEvent::new(
                            &spec.session_id,
                            &spec.run_id,
                            turn,
                            DeltaKind::Thinking,
                            delta,
                        ));
                    }
                    AssistantEvent::ToolCallDelta {
                        index,
                        id,
                        name,
                        arguments_delta,
                    } => accumulator.apply(index, id.as_deref(), name.as_deref(), &arguments_delta),
                    AssistantEvent::Usage(usage) => turn_usage = usage,
                    AssistantEvent::Finish { .. } => {}
                },
            }
        }

        if let Some(error) = stream_error {
            if !text.is_empty() {
                let content = MessageContent::text(&text);
                let _ = spec
                    .store
                    .append_message(
                        &spec.session_id,
                        Some(&spec.run_id),
                        "assistant",
                        &content.to_json(),
                        Some(spec.provider.model()),
                        Some(spec.provider.model()),
                        Some("executor"),
                    )
                    .await;
            }
            publish_error(spec, &error, "provider_stream");
            return NodeTurnOutcome::Error(error.summary());
        }

        total_usage.input += turn_usage.input;
        total_usage.output += turn_usage.output;
        total_usage.cache_read += turn_usage.cache_read;

        let tool_calls = accumulator.finish();
        let content = MessageContent::with_tools(&text, tool_calls.clone());
        if (!text.is_empty() || !tool_calls.is_empty())
            && let Err(error) = spec
                .store
                .append_message(
                    &spec.session_id,
                    Some(&spec.run_id),
                    "assistant",
                    &content.to_json(),
                    Some(spec.provider.model()),
                    Some(spec.provider.model()),
                    Some("executor"),
                )
                .await
        {
            tracing::warn!(%error, "助手消息落库失败");
        }
        let _ = spec
            .store
            .add_run_usage(&spec.run_id, turn_usage.total() as i64, 1)
            .await;

        let (executor_profile, executor_is_local) = spec
            .roles
            .as_ref()
            .and_then(|roles| roles.executor_profile())
            .map(|profile| (profile.name.clone(), profile.is_local()))
            .unwrap_or_else(|| (spec.provider.model().to_string(), false));
        record_call(
            spec,
            &CallStats {
                role: AgentRole::Executor,
                profile: executor_profile,
                model: spec.provider.model().to_string(),
                is_local: executor_is_local,
                usage: turn_usage,
                fallbacks: Vec::new(),
            },
            Some(turn),
        )
        .await;

        messages.push(ChatMessage {
            role: Role::Assistant,
            content: text,
            tool_calls: tool_calls.clone(),
            tool_call_id: None,
            tool_name: None,
        });

        if tool_calls.is_empty() {
            return NodeTurnOutcome::Stopped;
        }
        for call in &tool_calls {
            if spec.cancel.is_cancelled() {
                return NodeTurnOutcome::Cancelled;
            }
            run_tool(spec, messages, call).await;
        }
    }
}
