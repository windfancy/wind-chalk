//! 计划执行：纯 work 节点调度（无验收节点、无自动评估/重规划）。

use super::*;

/// 计划运行的进度：节点状态 + 尝试次数 + 可锚定资产（渲染指令时解析资产 id → 值）。
pub(super) struct PlanRunState {
    plan: crate::plan::Plan,
    plan_id: String,
    revision: i64,
    statuses: HashMap<String, NodeStatus>,
    attempts: HashMap<String, i64>,
    assets: Vec<crate::plan::PlanAsset>,
    /// 最近一次从服务层读到的探索事实（注入指令与关键情报共享）。
    facts: Vec<Value>,
}

impl PlanRunState {
    fn status_of(&self, key: &str) -> NodeStatus {
        self.statuses
            .get(key)
            .copied()
            .unwrap_or(NodeStatus::Pending)
    }

    /// 下一个要推进的节点：已有 Running（恢复中断 / 已派发子代理）优先，否则取 ready。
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
        let failed: Vec<&str> = self.plan.failed_nodes(&self.statuses);
        let current = self.current_node().map(|node| node.node_key);
        json!({
            "plan_id": self.plan_id,
            "revision": self.revision,
            "completed": completed,
            "failed": failed,
            "current": current,
            "turns": turns,
        })
        .to_string()
    }
}

/// 读取规划上下文（资产 / 未覆盖资产 / 既有发现），由服务层 `ToolEnv::invoke("plan_context")` 提供。
async fn load_plan_context(
    spec: &RunSpec,
) -> (Option<Value>, Vec<crate::plan::PlanAsset>) {
    let Some(env) = spec.env.clone() else {
        return (None, Vec::new());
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
            (Some(value), assets)
        }
        Err(error) => {
            tracing::warn!(%error, "读取规划上下文失败，按无资产上下文规划");
            (None, Vec::new())
        }
    }
}

/// 从规划上下文里取探索事实数组（缺失/异常按空处理）。
fn facts_of(context: Option<&Value>) -> Vec<Value> {
    context
        .and_then(|value| value.get("facts"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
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
    if let Some(facts) = context.get("facts").and_then(Value::as_array)
        && !facts.is_empty()
    {
        out.push_str("探索事实（fact=已确认 / negative=已否定方向，避免重复已否定工作）：\n");
        for fact in facts.iter().take(30) {
            let content: String = fact["content"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(180)
                .collect();
            let node = fact["node_key"].as_str().unwrap_or("-");
            let assets: Vec<&str> = fact["asset_ids"]
                .as_array()
                .map(|items| items.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let anchor = if assets.is_empty() {
                String::new()
            } else {
                format!("；资产 {}", assets.join(","))
            };
            out.push_str(&format!(
                "- [{}] {}（节点 {}）{}{}\n",
                fact["kind"].as_str().unwrap_or("fact"),
                content,
                node,
                anchor,
                fact["id"]
                    .as_str()
                    .map(|id| format!("；id {id}"))
                    .unwrap_or_default()
            ));
        }
    }
    if let Some(subagents) = context.get("subagents").and_then(Value::as_array)
        && !subagents.is_empty()
    {
        out.push_str("子代理过程摘要（已完成/运行中的并行探索，避免重复其工作）：\n");
        for row in subagents.iter().take(10) {
            let summary: String = row["result_summary"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(160)
                .collect();
            out.push_str(&format!(
                "- {} [{}] {}{}\n",
                row["id"].as_str().unwrap_or(""),
                row["status"].as_str().unwrap_or(""),
                row["name"].as_str().unwrap_or(""),
                if summary.is_empty() {
                    String::new()
                } else {
                    format!("：{summary}")
                }
            ));
        }
    }
    out.trim_end().to_string()
}

/// 关键情报块（写入 system prompt `[关键情报]`）：已确认/已否定事实、既有发现、子代理摘要。
fn render_intel_block(context: &Value) -> String {
    let mut lines: Vec<String> = Vec::new();
    if let Some(facts) = context.get("facts").and_then(Value::as_array) {
        for fact in facts.iter().take(24) {
            let content: String = fact["content"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect();
            if content.is_empty() {
                continue;
            }
            let node = fact["node_key"].as_str().unwrap_or("-");
            lines.push(format!(
                "- [{}] {}（节点 {}；id {}）",
                fact["kind"].as_str().unwrap_or("fact"),
                content,
                node,
                fact["id"].as_str().unwrap_or("")
            ));
        }
    }
    if let Some(findings) = context.get("findings").and_then(Value::as_array) {
        for finding in findings.iter().take(10) {
            let content: String = finding["content"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(160)
                .collect();
            if !content.is_empty() {
                lines.push(format!(
                    "- [发现] {} {}",
                    finding["id"].as_str().unwrap_or(""),
                    content
                ));
            }
        }
    }
    if let Some(subagents) = context.get("subagents").and_then(Value::as_array) {
        for row in subagents.iter().take(6) {
            let summary: String = row["result_summary"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(140)
                .collect();
            if !summary.is_empty() {
                lines.push(format!(
                    "- [子代理 {}] {}：{}",
                    row["id"].as_str().unwrap_or(""),
                    row["name"].as_str().unwrap_or(""),
                    summary
                ));
            }
        }
    }
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "[关键情报]\n（跨节点/子代理共享；fact=已确认，negative=已否定方向请勿重复，finding=发现；可用 record_fact 追加）\n{}",
        lines.join("\n")
    )
}

/// 与节点锚定资产相关的事实（注入节点指令，避免重复已否定方向）。
fn render_related_facts(node: &PlanNode, facts: &[Value]) -> String {
    if facts.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = Vec::new();
    for fact in facts {
        let fact_assets: Vec<&str> = fact["asset_ids"]
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let related = fact["node_key"].as_str() == Some(node.node_key.as_str())
            || node
                .asset_ids
                .iter()
                .any(|asset_id| fact_assets.contains(&asset_id.as_str()));
        if !related {
            continue;
        }
        let content: String = fact["content"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(200)
            .collect();
        if content.is_empty() {
            continue;
        }
        lines.push(format!(
            "- [{}] {}（节点 {}；id {}）",
            fact["kind"].as_str().unwrap_or("fact"),
            content,
            fact["node_key"].as_str().unwrap_or("-"),
            fact["id"].as_str().unwrap_or("")
        ));
        if lines.len() >= 8 {
            break;
        }
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!(
            "\n相关情报（共享事实；negative 为已否定方向，勿重复）：\n{}",
            lines.join("\n")
        )
    }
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

/// 把运行中的计划状态压成落库形态（用于初始保存与节点状态推进）。
fn build_save_plan(spec: &RunSpec, state: &PlanRunState, status: &str) -> SavePlan {
    SavePlan {
        id: state.plan_id.clone(),
        session_id: spec.session_id.clone(),
        run_id: spec.run_id.clone(),
        objective: state.plan.objective.clone(),
        revision: state.revision,
        status: status.to_string(),
        analysis: state.plan.analysis.clone(),
        nodes: state
            .plan
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| SavePlanNode {
                node_key: node.node_key.clone(),
                title: node.title.clone(),
                status: state.status_of(&node.node_key).as_str().to_string(),
                depends_on: node.depends_on.clone(),
                tool_hint: node.tool_hint.clone(),
                intent_json: node
                    .intent
                    .as_ref()
                    .and_then(|intent| serde_json::to_string(intent).ok()),
                asset_ids: node.asset_ids.clone(),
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
) -> Result<Option<PlanRunState>, String> {
    if let Some(plan_id) = spec.resume_plan_id.clone() {
        match spec.store.load_plan(&plan_id).await {
            Ok(Some(saved)) => {
                let owned = spec
                    .store
                    .session_in_tree(&spec.root_session_id, &saved.session_id)
                    .await
                    .map_err(|error| error.to_string())?;
                if !owned {
                    return Err(format!(
                        "计划 {plan_id} 不属于当前会话（所属会话 {}），拒绝恢复",
                        saved.session_id
                    ));
                }
                let (context, assets) = load_plan_context(spec).await;
                let facts = facts_of(context.as_ref());
                let mut nodes = Vec::new();
                for node in &saved.nodes {
                    let intent = node.intent_json.as_deref().and_then(|text| {
                        serde_json::from_str::<crate::plan::AttackIntent>(text).ok()
                    });
                    nodes.push(PlanNode {
                        node_key: node.node_key.clone(),
                        title: node.title.clone(),
                        depends_on: node.depends_on.clone(),
                        tool_hint: node.tool_hint.clone(),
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
                .map_err(|error| error.message)?;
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
                let done = statuses
                    .values()
                    .filter(|status| **status == NodeStatus::Done)
                    .count();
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
                    let intel = context.as_ref().map(render_intel_block).unwrap_or_default();
                    if !intel.is_empty() {
                        system.content.push_str("\n\n");
                        system.content.push_str(&intel);
                    }
                }
                return Ok(Some(PlanRunState {
                    plan,
                    plan_id: saved.id,
                    revision: saved.revision,
                    statuses,
                    attempts,
                    assets,
                    facts,
                }));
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
                return Ok(None);
            }
            Err(error) => {
                tracing::warn!(%error, "读取计划失败");
                return Ok(None);
            }
        }
    }

    if !spec.enable_planning {
        return Ok(None);
    }
    let Some(roles) = spec.roles.clone() else {
        return Ok(None);
    };
    if !roles.has_role(AgentRole::Planner) {
        return Ok(None);
    }
    let goal = messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)
        .map(|message| message.content.clone())
        .unwrap_or_default();
    if goal.trim().is_empty() {
        return Ok(None);
    }

    // 给 planner 的会话背景：经验层记忆（带资产/证据/范围锚点）+ 最近几轮对话（截短）。
    let mut background = String::new();
    if spec.memory_enabled
        && spec.memory_planner_experience_tokens > 0
        && let Some(memory) = &spec.memory
    {
        let now = wc_core::clock::now_rfc3339();
        let day = now.get(..10).unwrap_or("");
        if let Ok(entries) = memory.recall(&spec.root_session_id, day).await {
            let scoped = crate::memory::filter_experience_for_scope(
                entries,
                &spec.memory_scope_key,
                spec.memory_scope_isolated,
            );
            let ordered = crate::memory::order_for_recall_for_query(scoped, &goal);
            let (block, used) = crate::memory::experience_block(
                &ordered,
                spec.memory_planner_experience_tokens,
            );
            if !block.is_empty() {
                background.push_str(block.trim_end());
                background.push('\n');
                publish(
                    spec,
                    Channel::System,
                    "notice",
                    "memory_manager",
                    json!({
                        "code": "memory.planner_recalled",
                        "text": format!("规划阶段注入 {used} 条经验记忆（授权范围 {}）", spec.memory_scope_key),
                        "level": "info",
                        "entries": used,
                    }),
                );
            }
        }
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
    let (plan_context, assets) = load_plan_context(spec).await;
    if let Some(context) = &plan_context {
        let context_text = render_plan_context_background(context);
        if !context_text.is_empty() {
            background.push_str(&context_text);
            background.push('\n');
        }
    }
    let background = (!background.trim().is_empty()).then_some(background);

    let mut tool_context = String::new();
    for (name, _, _) in spec.tools.spec_tuples() {
        tool_context.push_str(&format!("- {name}\n"));
    }
    let mut recommended: Vec<&'static wc_tools::catalog::ToolMeta> = Vec::new();
    let mut push_meta = |meta: &'static wc_tools::catalog::ToolMeta| {
        if recommended.len() < 8 && !recommended.iter().any(|item| item.name == meta.name) {
            recommended.push(meta);
        }
    };
    let selected_skills = crate::prompt::select_skills(&spec.prompt_resources, &goal, 3);
    for skill in &selected_skills {
        if skill.tool_chain.is_empty() {
            continue;
        }
        tool_context.push_str(&format!(
            "- 场景技能 {} → 推荐工具链：{}\n",
            skill.name,
            skill.tool_chain.join(" → ")
        ));
        for name in &skill.tool_chain {
            if let Some(meta) = crate::prompt::catalog_meta(name) {
                push_meta(meta);
            }
        }
    }
    for meta in crate::prompt::select_tool_hints(&goal, 8) {
        push_meta(meta);
    }
    if !recommended.is_empty() {
        tool_context.push_str("推荐工具（优先选用，tool_hint 填工具名）：\n");
        for meta in &recommended {
            tool_context.push_str(&format!("- {}：{}\n", meta.name, meta.summary));
        }
    }
    if spec.tools.has_deferred() {
        tool_context.push_str(
            "- 其余工具用 tool_list 查看目录、tool_list {\"name\":\"工具名\"} 查看参数与用法，并通过 tool_call 调用\n",
        );
    }
    if spec.board_tools {
        tool_context.push_str(
            "- task_board_list / task_board_create / task_board_update / board_finding_add：任务白板与数据共享（只读看板）工具\n",
        );
    }
    if let Some(output_dir) = &spec.output_dir
        && let Ok(relative) = output_dir.strip_prefix(&spec.workdir)
    {
        tool_context.push_str(&format!(
            "- 会话产物目录（相对工作空间）：{}（含 report/ scripts/ doc/ artifacts/ evidence/）\n",
            relative.to_string_lossy().replace('\\', "/")
        ));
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
            let facts = facts_of(plan_context.as_ref());
            let state = PlanRunState {
                plan,
                plan_id,
                revision: 0,
                statuses: HashMap::new(),
                attempts: HashMap::new(),
                assets,
                facts,
            };
            let save = build_save_plan(spec, &state, "active");
            if let Err(error) = spec.store.save_plan(save).await {
                tracing::warn!(%error, "保存计划失败");
            }
            publish(
                spec,
                Channel::Plan,
                "created",
                "plan_manager",
                json!({
                    "revision": 0,
                    "plan_id": state.plan_id,
                    "objective": state.plan.objective,
                    "analysis": state.plan.analysis,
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
                        "depends_on": node.depends_on,
                        "tool_hint": node.tool_hint,
                        "intent": node.intent,
                        "asset_ids": node.asset_ids,
                    }),
                );
            }
            if spec.board_tools {
                for (index, node) in state.plan.nodes.iter().enumerate() {
                    let description = match (&node.intent, &node.tool_hint) {
                        (Some(intent), Some(hint)) => {
                            Some(format!("{}；建议工具：{hint}", intent.summary()))
                        }
                        (Some(intent), None) => Some(intent.summary()),
                        (None, hint) => hint.clone(),
                    };
                    if let Err(error) = spec
                        .store
                        .board_sync_plan_task(
                            &spec.root_session_id,
                            Some(&spec.run_id),
                            &node.node_key,
                            &node.title,
                            description.as_deref(),
                            "pending",
                            Some("executor"),
                            index as i64,
                        )
                        .await
                    {
                        tracing::warn!(%error, node = %node.node_key, "同步计划任务到白板失败");
                    }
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
                let intel = plan_context
                    .as_ref()
                    .map(render_intel_block)
                    .unwrap_or_default();
                if !intel.is_empty() {
                    system.content.push_str("\n\n");
                    system.content.push_str(&intel);
                }
            }
            Ok(Some(state))
        }
        Err(error) => {
            tracing::warn!(%error, "planner 生成计划失败，终止本次运行（不再退回无计划执行）");
            publish(
                spec,
                Channel::System,
                "notice",
                "plan_manager",
                json!({
                    "code": "planner_failed",
                    "text": format!(
                        "规划失败：{}。本次未执行任何节点；请补充目标/范围/约束后重新发送消息，系统会重新规划。",
                        truncate_text(&error.summary(), 240)
                    ),
                    "level": "error",
                }),
            );
            Err(error.summary())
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
        out.push_str(&format!("- {} {}", node.node_key, node.title));
        if !node.depends_on.is_empty() {
            out.push_str(&format!("，依赖 {}", node.depends_on.join(",")));
        }
        if let Some(hint) = &node.tool_hint
            && !hint.trim().is_empty()
        {
            out.push_str(&format!("，建议工具 {hint}"));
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

/// 单个节点的指令文本（发通道 + 注入上下文）：带攻击意图与锚定资产（id → 具体值）与相关共享情报。
pub(super) fn render_instruction(
    node: &PlanNode,
    assets: &[crate::plan::PlanAsset],
    facts: &[Value],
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
    let related = render_related_facts(node, facts);
    if !related.is_empty() {
        out.push_str(&related);
    }
    if let Some(hint) = &node.tool_hint
        && !hint.trim().is_empty()
    {
        out.push_str(&format!("\n建议工具：{hint}"));
    }
    out.push_str("\n完成后不要再调用工具，直接用一段话说明你做了什么、结果如何。");
    out
}

/// 节点终态沉淀一条探索事实（成功=result / 执行失败=failed，均写 kind=fact——
/// 不再把普通执行失败写成 negative「已否定方向」封锁后续探索）。
async fn record_node_fact(
    spec: &RunSpec,
    node: &PlanNode,
    success: bool,
    reason: &str,
    summary: &str,
    evidence_ids: &[String],
) {
    let Some(env) = spec.env.clone() else {
        return;
    };
    let content = if success {
        format!(
            "节点 {}「{}」完成（outcome=success）：{}{}",
            node.node_key,
            node.title,
            reason,
            if summary.is_empty() {
                String::new()
            } else {
                format!("；执行摘要：{summary}")
            }
        )
    } else {
        format!(
            "节点 {}「{}」执行失败（outcome=failed）：{reason}",
            node.node_key, node.title
        )
    };
    if let Err(error) = env
        .invoke(
            "fact_record",
            json!({
                "content": content,
                "kind": "fact",
                "fact_type": if success { "result" } else { "failed" },
                "asset_ids": &node.asset_ids,
                "evidence_ids": evidence_ids,
                "node_key": &node.node_key,
                "source": "executor",
                "run_id": &spec.run_id,
            }),
        )
        .await
    {
        tracing::warn!(%error, node = %node.node_key, "节点事实记录失败");
    }
}

/// 取本节点执行窗口内最后一条非空 assistant 文本（只从节点开始下标之后取，避免串用上一节点摘要）。
fn last_assistant_after(messages: &[ChatMessage], start: usize) -> Option<String> {
    messages
        .iter()
        .skip(start)
        .rev()
        .filter_map(|message| {
            let text = message.content.trim();
            if text.is_empty() {
                return None;
            }
            if message.role == Role::Assistant {
                return Some(truncate_text(text, 600));
            }
            if text.starts_with("[子代理执行结果]") {
                return Some(truncate_text(text, 600));
            }
            None
        })
        .next()
}

/// 取消并回收所有已预派发但尚未收割的子代理（防止父计划结束仍在后台跑）。
async fn cleanup_prefetched(spec: &RunSpec, prefetched: &mut HashMap<String, String>) {
    if prefetched.is_empty() {
        return;
    }
    let Some(handler) = spec.subagent_handler.clone() else {
        prefetched.clear();
        return;
    };
    for (node_key, subagent_id) in prefetched.drain() {
        let _ = handler
            .call(
                crate::subagents::CANCEL_SUBAGENT_TOOL,
                &json!({ "subagent_id": subagent_id }).to_string(),
            )
            .await;
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            handler.wait(&subagent_id),
        )
        .await;
        tracing::info!(node = %node_key, subagent = %subagent_id, "已取消并回收未收割的预派发子代理");
    }
}

/// 把尚未执行的节点标为 Skipped（预算耗尽/取消等场景绝不标 Failed）。
async fn mark_pending_skipped(spec: &RunSpec, state: &mut PlanRunState, reason: &str) {
    let pending: Vec<String> = state
        .plan
        .nodes
        .iter()
        .filter(|node| !state.status_of(&node.node_key).is_terminal())
        .map(|node| node.node_key.clone())
        .collect();
    for key in pending {
        state.statuses.insert(key.clone(), NodeStatus::Skipped);
        let _ = spec
            .store
            .set_node_status(&state.plan_id, &key, "skipped", None)
            .await;
        publish(
            spec,
            Channel::Plan,
            "task.status",
            "plan_manager",
            json!({
                "task_id": key,
                "status": "skipped",
                "reason": reason,
            }),
        );
        if spec.board_tools {
            let _ = spec
                .store
                .board_set_task_status_by_node(
                    &spec.root_session_id,
                    &key,
                    "skipped",
                    None,
                    Some("运行中止，节点未执行"),
                )
                .await;
        }
    }
}

/// 带计划的运行：按节点推进（纯 work 节点；无验收节点、无评估/自动重规划）。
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
    // subagents.auto：已派发并置 Running 的节点（node_key -> subagent_id）
    let mut prefetched: HashMap<String, String> = HashMap::new();

    loop {
        if spec.cancel.is_cancelled() {
            cleanup_prefetched(&spec, &mut prefetched).await;
            return finalize(&spec, "cancelled", None, turns, total_usage, started).await;
        }
        if run_timeout_reached(&spec, started) {
            cleanup_prefetched(&spec, &mut prefetched).await;
            mark_pending_skipped(&spec, &mut state, "run_timeout").await;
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
            cleanup_prefetched(&spec, &mut prefetched).await;
            mark_pending_skipped(&spec, &mut state, "budget_exhausted").await;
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
            cleanup_prefetched(&spec, &mut prefetched).await;
            mark_pending_skipped(&spec, &mut state, "budget_exhausted").await;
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

        // 自动并发派发：把当前 ready 的 work 节点交给子代理；派发成功即把节点置为 Running，
        // 避免仍停留在 Pending 被重复派发或被当作未开始节点。
        if spec.auto_subagents
            && let Some(handler) = spec.subagent_handler.clone()
        {
            let ready: Vec<PlanNode> = state
                .plan
                .ready_nodes(&state.statuses)
                .into_iter()
                .cloned()
                .collect();
            for ready_node in ready {
                let request = crate::subagents::SubagentSpawnRequest {
                    node_key: Some(ready_node.node_key.clone()),
                    task_id: None,
                    title: ready_node.title.clone(),
                    instruction: render_instruction(&ready_node, &state.assets, &state.facts),
                    acceptance: None,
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
                        state
                            .statuses
                            .insert(ready_node.node_key.clone(), NodeStatus::Running);
                        let _ = spec
                            .store
                            .set_node_status(
                                &state.plan_id,
                                &ready_node.node_key,
                                "running",
                                aattempts(&state, &ready_node.node_key),
                            )
                            .await;
                        publish(
                            &spec,
                            Channel::Plan,
                            "task.status",
                            "plan_manager",
                            json!({
                                "task_id": ready_node.node_key,
                                "status": "running",
                                "from": "pending",
                                "via_subagent": true,
                            }),
                        );
                        if spec.board_tools {
                            let _ = spec
                                .store
                                .board_set_task_status_by_node(
                                    &spec.root_session_id,
                                    &ready_node.node_key,
                                    "in_progress",
                                    None,
                                    Some("已派发子代理执行"),
                                )
                                .await;
                        }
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

        // 依赖失败/跳过的下游立即标 Skipped（向下游传播），杜绝永久 Pending。
        let newly_skipped = state.plan.propagate_skips(&mut state.statuses);
        for key in newly_skipped {
            let _ = spec
                .store
                .set_node_status(&state.plan_id, &key, "skipped", None)
                .await;
            publish(
                &spec,
                Channel::Plan,
                "task.status",
                "plan_manager",
                json!({
                    "task_id": key,
                    "status": "skipped",
                    "reason": "dependency_failed",
                }),
            );
            if spec.board_tools {
                let _ = spec
                    .store
                    .board_set_task_status_by_node(
                        &spec.root_session_id,
                        &key,
                        "skipped",
                        None,
                        Some("上游节点失败/跳过，未执行"),
                    )
                    .await;
            }
        }

        let Some(node) = state.current_node() else {
            // 全部节点已终态：输出汇总并按结果定 run 终态。
            let (done, failed, skipped, open) = state.plan.status_counts(&state.statuses);
            let failed_keys = state.plan.failed_nodes(&state.statuses);
            let nodes: Vec<Value> = state
                .plan
                .nodes
                .iter()
                .map(|item| {
                    json!({
                        "task_id": item.node_key,
                        "title": item.title,
                        "status": state.status_of(&item.node_key).as_str(),
                    })
                })
                .collect();
            let summary_text = if failed == 0 && open == 0 {
                format!(
                    "计划执行完成：共 {} 个节点，完成 {done}，跳过 {skipped}",
                    state.plan.nodes.len()
                )
            } else {
                format!(
                    "计划执行结束：共 {} 个节点，完成 {done}，失败 {failed}（{}），跳过 {skipped}",
                    state.plan.nodes.len(),
                    failed_keys.join(", ")
                )
            };
            publish(
                &spec,
                Channel::Execution,
                "summary",
                "plan_manager",
                json!({
                    "plan_id": state.plan_id,
                    "objective": state.plan.objective,
                    "total": state.plan.nodes.len(),
                    "done": done,
                    "failed": failed,
                    "skipped": skipped,
                    "pending_or_running": open,
                    "failed_nodes": failed_keys,
                    "nodes": nodes,
                    "text": summary_text,
                }),
            );
            let plan_status = if failed == 0 && open == 0 {
                "completed"
            } else {
                "failed"
            };
            if let Err(error) = spec
                .store
                .set_plan_status(&state.plan_id, plan_status, state.revision)
                .await
            {
                tracing::warn!(%error, "更新计划终态失败");
            }
            let error = (plan_status == "failed").then_some(summary_text);
            return finalize(&spec, plan_status, error, turns, total_usage, started).await;
        };

        // ---- 标记运行中 + 发布指令（预派发节点已是 Running，不重复发布）----
        let attempts_now = state.attempts.get(&node.node_key).copied().unwrap_or(0);
        let from_status = state.status_of(&node.node_key);
        let already_running = from_status == NodeStatus::Running;
        if !already_running {
            state
                .statuses
                .insert(node.node_key.clone(), NodeStatus::Running);
            let _ = spec
                .store
                .set_node_status(&state.plan_id, &node.node_key, "running", Some(attempts_now))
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
        }
        tracing::info!(
            session = %spec.session_id,
            run = %spec.run_id,
            node = %node.node_key,
            title = %node.title,
            "开始执行任务节点"
        );
        let node_start_index = messages.len();
        let instruction = render_instruction(&node, &state.assets, &state.facts);
        publish(
            &spec,
            Channel::Plan,
            "instruction.issued",
            "plan_manager",
            json!({
                "task_id": node.node_key,
                "revision": state.revision,
                "instruction": instruction,
            }),
        );
        messages.push(ChatMessage::user(instruction));

        // ---- 执行节点（预派发子代理优先收割；否则父代理本地执行）----
        let mut node_error: Option<String> = None;
        let mut via_subagent = false;
        let mut subagent_summary: Option<String> = None;
        if let Some(subagent_id) = prefetched.remove(&node.node_key) {
            via_subagent = true;
            if let Some(handler) = spec.subagent_handler.clone() {
                let wait = handler.wait(&subagent_id);
                tokio::select! {
                    _ = spec.cancel.cancelled() => {
                        let _ = handler
                            .call(
                                crate::subagents::CANCEL_SUBAGENT_TOOL,
                                &json!({ "subagent_id": subagent_id }).to_string(),
                            )
                            .await;
                        cleanup_prefetched(&spec, &mut prefetched).await;
                        return finalize(&spec, "cancelled", None, turns, total_usage, started).await;
                    }
                    _ = sleep_until_run_deadline(&spec) => {
                        let _ = handler
                            .call(
                                crate::subagents::CANCEL_SUBAGENT_TOOL,
                                &json!({ "subagent_id": subagent_id }).to_string(),
                            )
                            .await;
                        cleanup_prefetched(&spec, &mut prefetched).await;
                        mark_pending_skipped(&spec, &mut state, "run_timeout").await;
                        return finalize_run_timeout(&spec, turns, total_usage, started).await;
                    }
                    result = wait => match result {
                        Ok(result) => {
                            let summary = result.result_summary.clone().unwrap_or_default();
                            let status = result.status.clone();
                            subagent_summary = (!summary.is_empty()).then(|| truncate_text(&summary, 600));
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
                    },
                }
            } else {
                node_error = Some("子代理回调不可用".to_string());
            }
        } else {
            match run_node_turns(&spec, &mut messages, &tool_specs, &mut turns, &mut total_usage)
                .await
            {
                NodeTurnOutcome::Stopped => {}
                NodeTurnOutcome::Paused { signature } => {
                    let _ = spec
                        .store
                        .save_checkpoint(&spec.run_id, &state.checkpoint_json(turns))
                        .await;
                    cleanup_prefetched(&spec, &mut prefetched).await;
                    return finalize(
                        &spec,
                        "paused",
                        Some(format!("循环检测命中（{signature}），已暂停等待人工")),
                        turns,
                        total_usage,
                        started,
                    )
                    .await;
                }
                NodeTurnOutcome::Cancelled => {
                    cleanup_prefetched(&spec, &mut prefetched).await;
                    return finalize(&spec, "cancelled", None, turns, total_usage, started).await;
                }
                NodeTurnOutcome::Timeout => {
                    cleanup_prefetched(&spec, &mut prefetched).await;
                    mark_pending_skipped(&spec, &mut state, "run_timeout").await;
                    return finalize_run_timeout(&spec, turns, total_usage, started).await;
                }
                NodeTurnOutcome::BudgetExhausted => {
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
                    cleanup_prefetched(&spec, &mut prefetched).await;
                    mark_pending_skipped(&spec, &mut state, "budget_exhausted").await;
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
                NodeTurnOutcome::Error(message) => {
                    node_error = Some(message);
                }
            }
        }
        if spec.cancel.is_cancelled() {
            cleanup_prefetched(&spec, &mut prefetched).await;
            return finalize(&spec, "cancelled", None, turns, total_usage, started).await;
        }

        // ---- 节点终态：直接按执行结果判定（无验收评估）----
        let success = node_error.is_none();
        let next_attempt = attempts_now + 1;
        state.attempts.insert(node.node_key.clone(), next_attempt);
        let terminal = if success {
            NodeStatus::Done
        } else {
            NodeStatus::Failed
        };
        state.statuses.insert(node.node_key.clone(), terminal);
        let reason = node_error.clone().unwrap_or_else(|| match &subagent_summary {
            Some(summary) => format!("子代理执行完成：{summary}"),
            None => "节点执行完成".to_string(),
        });
        if let Err(error) = spec
            .store
            .set_node_status(
                &state.plan_id,
                &node.node_key,
                terminal.as_str(),
                Some(next_attempt),
            )
            .await
        {
            tracing::warn!(%error, node = %node.node_key, "更新节点终态失败");
        }
        publish(
            &spec,
            Channel::Plan,
            "task.status",
            "plan_manager",
            json!({
                "task_id": node.node_key,
                "status": terminal.as_str(),
                "reason": reason,
                "via_subagent": via_subagent,
            }),
        );
        let summary = subagent_summary
            .or_else(|| last_assistant_after(&messages, node_start_index))
            .unwrap_or_default();
        if spec.board_tools {
            let note = if success {
                format!(
                    "节点执行完成（{}）",
                    if via_subagent { "子代理" } else { "父代理" }
                )
            } else {
                format!("节点执行失败：{reason}")
            };
            if let Err(error) = spec
                .store
                .board_set_task_status_by_node(
                    &spec.root_session_id,
                    &node.node_key,
                    if success { "done" } else { "failed" },
                    (!summary.is_empty()).then_some(summary.as_str()),
                    Some(&note),
                )
                .await
            {
                tracing::warn!(%error, node = %node.node_key, "同步白板任务终态失败");
            }
        }
        if let Err(error) = spec
            .store
            .save_checkpoint(&spec.run_id, &state.checkpoint_json(turns))
            .await
        {
            tracing::warn!(%error, node = %node.node_key, "保存检查点失败");
        }
        let evidence_ids = spec
            .store
            .evidence_for_run(&spec.run_id)
            .await
            .unwrap_or_default();
        record_node_fact(
            &spec,
            &node,
            success,
            &reason,
            &summary,
            &evidence_ids,
        )
        .await;
        if !success {
            tracing::warn!(
                session = %spec.session_id,
                node = %node.node_key,
                reason = %reason,
                "计划节点执行失败"
            );
        }
        // 刷新共享事实与资产（不触发自动重规划）。
        let (context, fresh_assets) = load_plan_context(&spec).await;
        if !fresh_assets.is_empty() {
            state.assets = fresh_assets;
        }
        state.facts = facts_of(context.as_ref());
    }
}

fn aattempts(state: &PlanRunState, key: &str) -> Option<i64> {
    Some(state.attempts.get(key).copied().unwrap_or(0))
}

/// 一个工作节点内的模型/工具轮次，直到模型不再调用工具。
pub(super) enum NodeTurnOutcome {
    Stopped,
    Cancelled,
    Paused { signature: String },
    Timeout,
    BudgetExhausted,
    Error(String),
}

pub(super) async fn run_node_turns(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    tool_specs: &[ToolSpec],
    turns: &mut usize,
    total_usage: &mut Usage,
) -> NodeTurnOutcome {
    loop {
        if *turns >= spec.budget.max_turns.max(1) {
            return NodeTurnOutcome::BudgetExhausted;
        }
        if spec.cancel.is_cancelled() {
            return NodeTurnOutcome::Cancelled;
        }
        let turn = *turns;
        *turns += 1;

        // 计划模式也要消费 steer 排队输入（避免滞留跨 run 乱入）。
        inject_queued(spec, messages, &["steer"]).await;

        // 上下文压缩（与普通路径同一套配置/阈值：先判 should_compact 再调 compact_now，
        // 不在未达阈值时每轮写假 skipped 记录/事件）。
        if let Some(roles) = spec.roles.clone() {
            let system_text = messages
                .first()
                .map(|message| message.content.clone())
                .unwrap_or_default();
            let tokens_now = crate::context::request_tokens(&system_text, tool_specs, messages);
            if crate::context::should_compact(&spec.compaction, spec.context_window, tokens_now) {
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
        }

        let mut overflow_retried = false;
        let mut stream = loop {
            let request = ChatRequest {
                model: String::new(),
                messages: messages.clone(),
                tools: tool_specs.to_vec(),
                temperature: None,
                max_output: None,
                thinking: None,
            };
            let stream_result = tokio::select! {
                _ = spec.cancel.cancelled() => return NodeTurnOutcome::Cancelled,
                _ = sleep_until_run_deadline(spec) => return NodeTurnOutcome::Timeout,
                result = spec.provider.stream(request) => result,
            };
            match stream_result {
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
        let mut finish_reason: Option<String> = None;

        loop {
            let next = tokio::select! {
                _ = spec.cancel.cancelled() => {
                    drop(stream);
                    return NodeTurnOutcome::Cancelled;
                }
                _ = sleep_until_run_deadline(spec) => {
                    drop(stream);
                    return NodeTurnOutcome::Timeout;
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
                    AssistantEvent::Finish { reason } => finish_reason = reason,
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
        total_usage.cache_creation += turn_usage.cache_creation;

        let mut tool_calls = accumulator.finish();
        let truncated = finish_reason
            .as_deref()
            .is_some_and(is_truncated_finish);
        if truncated {
            tool_calls.clear();
        }
        if (!text.is_empty() || !tool_calls.is_empty())
            && let Err(error) = spec
                .store
                .append_message(
                    &spec.session_id,
                    Some(&spec.run_id),
                    "assistant",
                    &MessageContent::with_tools(&text, tool_calls.clone()).to_json(),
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

        let executor = spec
            .roles
            .as_ref()
            .and_then(|roles| roles.executor_profile())
            .cloned();
        let (executor_profile, executor_is_local, executor_pricing) = match executor {
            Some(profile) => (
                profile.name.clone(),
                profile.is_local(),
                profile.pricing.clone(),
            ),
            None => (spec.provider.model().to_string(), false, None),
        };
        record_call(
            spec,
            &CallStats {
                role: AgentRole::Executor,
                profile: executor_profile,
                model: spec.provider.model().to_string(),
                is_local: executor_is_local,
                usage: turn_usage,
                fallbacks: Vec::new(),
                pricing: executor_pricing,
            },
            Some(turn),
        )
        .await;

        if truncated {
            if !text.is_empty() {
                messages.push(ChatMessage::assistant(text));
            }
            publish(
                spec,
                Channel::System,
                "notice",
                "run_manager",
                json!({
                    "code": "output_truncated",
                    "text": format!("模型输出因长度上限被截断（E_OUTPUT_TRUNCATED，finish_reason={}）；半截工具调用已丢弃", finish_reason.unwrap_or_default()),
                    "level": "warn",
                }),
            );
            messages.push(ChatMessage::user(
                "你的上一条输出因长度上限被截断。请缩短单条工具参数或分批调用后重试；不要依赖被截断的半截内容。",
            ));
            continue;
        }

        // 空响应（0 正文 0 工具）不 push 内存 Assistant，保持内存与 DB 一致。
        if !text.is_empty() || !tool_calls.is_empty() {
            messages.push(ChatMessage {
                role: Role::Assistant,
                content: text,
                tool_calls: tool_calls.clone(),
                tool_call_id: None,
                tool_name: None,
            });
        }

        if tool_calls.is_empty() {
            return NodeTurnOutcome::Stopped;
        }
        let mut pending_notices: Vec<String> = Vec::new();
        let mut signal: Option<NodeTurnOutcome> = None;
        for call in &tool_calls {
            if signal.is_some() {
                let placeholder = "（运行已中止，该工具调用未执行）";
                let content =
                    MessageContent::tool_result_named(&call.id, &call.name, placeholder);
                let _ = spec
                    .store
                    .append_message(
                        &spec.session_id,
                        Some(&spec.run_id),
                        "tool",
                        &content.to_json(),
                        None,
                        None,
                        None,
                    )
                    .await;
                messages.push(ChatMessage {
                    role: Role::Tool,
                    content: placeholder.to_string(),
                    tool_calls: Vec::new(),
                    tool_call_id: Some(call.id.clone()),
                    tool_name: Some(call.name.clone()),
                });
                continue;
            }
            match run_tool(spec, messages, call).await {
                ToolSignal::Continue => {}
                ToolSignal::Notice(text) => pending_notices.push(text),
                ToolSignal::Pause { signature } => {
                    signal = Some(NodeTurnOutcome::Paused { signature });
                }
                ToolSignal::Fail { signature } => {
                    signal = Some(NodeTurnOutcome::Error(format!(
                        "循环检测命中（{signature}）"
                    )));
                }
            }
        }
        for notice in pending_notices {
            let _ = spec
                .store
                .append_message(
                    &spec.session_id,
                    Some(&spec.run_id),
                    "user",
                    &MessageContent::text(&notice).to_json(),
                    None,
                    None,
                    None,
                )
                .await;
            messages.push(ChatMessage::user(notice));
        }
        if let Some(outcome) = signal {
            return outcome;
        }
        if spec.cancel.is_cancelled() {
            return NodeTurnOutcome::Cancelled;
        }
    }
}
