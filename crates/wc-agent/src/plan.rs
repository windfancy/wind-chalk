//! 计划模型与校验（M3）：纯 `work` 任务节点、依赖图与资产锚定。
//!
//! 计划只包含任务节点（不再有 check 验收节点、验收定义或判定字段）：
//! 1. 目标和节点非空；
//! 2. `node_key` 唯一；
//! 3. 依赖必须存在且不能自指；
//! 4. 依赖图无环；
//! 5. 节点只接受 `key / title / depends_on / tool_hint / intent / asset_ids`（旧字段按严格 schema 拒绝）。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use serde::{Deserialize, Serialize};

/// 节点状态（`pending → running → done | failed | skipped`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    Pending,
    Running,
    Done,
    Failed,
    Skipped,
}

impl NodeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "pending" => Some(Self::Pending),
            "running" => Some(Self::Running),
            "done" => Some(Self::Done),
            "failed" => Some(Self::Failed),
            "skipped" => Some(Self::Skipped),
            _ => None,
        }
    }

    /// 是否已经结束（不再被调度）。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Skipped)
    }

    /// 是否成功完成。
    pub fn is_success(self) -> bool {
        matches!(self, Self::Done)
    }
}

/// 攻击意图（安全测试节点）：锚定资产上的攻击假设、验证方式与证据要求。
///
/// 通用工程节点可以不带；安全测试目标下由 planner 产出并随计划落库，
/// 执行节点指令与计划面板都会展示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AttackIntent {
    /// 攻击假设：怀疑目标存在什么问题。
    #[serde(default)]
    pub hypothesis: String,
    /// 漏洞 / 风险类别（如 idor / sqli / xss / exposure / misconfig / secret）。
    #[serde(default)]
    pub vuln_class: String,
    /// 验证方式：用什么工具/请求与判定条件验证该假设。
    #[serde(default)]
    pub verify_method: String,
    /// 证据要求：需要保留哪些证据（请求/响应/命令输出/文件等）。
    #[serde(default)]
    pub evidence_required: String,
    /// 预期严重度（low / medium / high / critical，可选）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
}

impl AttackIntent {
    /// 单行摘要（计划概览、节点指令与通道事件用）。
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.hypothesis.is_empty() {
            parts.push(format!("假设：{}", self.hypothesis));
        }
        if !self.vuln_class.is_empty() {
            parts.push(format!("类别：{}", self.vuln_class));
        }
        if !self.verify_method.is_empty() {
            parts.push(format!("验证：{}", self.verify_method));
        }
        if !self.evidence_required.is_empty() {
            parts.push(format!("证据：{}", self.evidence_required));
        }
        if let Some(severity) = self
            .severity
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            parts.push(format!("严重度：{severity}"));
        }
        parts.join("；")
    }
}

/// 规划时可锚定的资产（由服务层按当前 `TargetScope` 过滤后提供）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanAsset {
    pub id: String,
    pub kind: String,
    pub value: String,
    #[serde(default)]
    pub label: String,
}

/// 计划节点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanNode {
    /// 节点键（模型常写成 `id`，用别名兼容）。
    #[serde(alias = "id")]
    pub node_key: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_hint: Option<String>,
    /// 攻击意图（安全测试节点）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<AttackIntent>,
    /// 锚定的资产 id（必须来自规划时提供的资产清单）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asset_ids: Vec<String>,
}

/// 计划。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    #[serde(default)]
    pub objective: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysis: Option<String>,
    #[serde(default)]
    pub nodes: Vec<PlanNode>,
}

/// 计划校验错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanError {
    pub message: String,
}

impl PlanError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PlanError {}

/// 计划节点数上限（与设置 `planning.max_nodes` 的上限一致）。
pub const MAX_PLAN_NODES: usize = 20;

/// 校验并规范化一份计划（trim 标题、去重依赖、检查图）。
pub fn parse_plan(mut plan: Plan, max_nodes: usize) -> Result<Plan, PlanError> {
    plan.objective = plan.objective.trim().to_string();
    if plan.objective.is_empty() {
        return Err(PlanError::new("计划缺少 objective"));
    }
    if plan.nodes.is_empty() {
        return Err(PlanError::new("计划至少需要一个节点"));
    }
    if plan.nodes.len() > max_nodes {
        return Err(PlanError::new(format!(
            "节点数 {} 超过上限 {max_nodes}",
            plan.nodes.len()
        )));
    }

    let mut seen: BTreeSet<String> = BTreeSet::new();
    for node in &mut plan.nodes {
        node.node_key = node.node_key.trim().to_string();
        node.title = node.title.trim().to_string();
        if node.node_key.is_empty() {
            return Err(PlanError::new("节点缺少 node_key/id"));
        }
        if !seen.insert(node.node_key.clone()) {
            return Err(PlanError::new(format!("节点键重复: {}", node.node_key)));
        }
        if node.title.is_empty() {
            return Err(PlanError::new(format!("节点 {} 缺少标题", node.node_key)));
        }
        // 依赖去重并保持顺序
        let mut deps: Vec<String> = Vec::new();
        for dep in &node.depends_on {
            let dep = dep.trim().to_string();
            if dep.is_empty() || deps.contains(&dep) {
                continue;
            }
            deps.push(dep);
        }
        node.depends_on = deps;
        // 攻击意图规范化与最小校验：写了 intent 就必须有假设与验证方式（防空壳意图）。
        if let Some(intent) = &mut node.intent {
            intent.hypothesis = intent.hypothesis.trim().to_string();
            intent.vuln_class = intent.vuln_class.trim().to_string();
            intent.verify_method = intent.verify_method.trim().to_string();
            intent.evidence_required = intent.evidence_required.trim().to_string();
            intent.severity = intent
                .severity
                .as_deref()
                .map(|text| text.trim().to_ascii_lowercase())
                .filter(|text| !text.is_empty());
            if intent.hypothesis.is_empty() || intent.verify_method.is_empty() {
                return Err(PlanError::new(format!(
                    "节点 {} 的 intent 缺少攻击假设 hypothesis 或验证方式 verify_method（安全测试节点必须写清怀疑什么、怎么验证）",
                    node.node_key
                )));
            }
        }
        // 资产锚定去重并保持顺序（存在性/范围由 validate_asset_anchors 按当前资产清单校验）。
        let mut assets: Vec<String> = Vec::new();
        for asset_id in &node.asset_ids {
            let asset_id = asset_id.trim().to_string();
            if asset_id.is_empty() || assets.contains(&asset_id) {
                continue;
            }
            assets.push(asset_id);
        }
        node.asset_ids = assets;
    }

    // 依赖存在性 + 自指
    for node in &plan.nodes {
        for dep in &node.depends_on {
            if dep == &node.node_key {
                return Err(PlanError::new(format!("节点 {} 依赖了自己", node.node_key)));
            }
            if !seen.contains(dep) {
                return Err(PlanError::new(format!(
                    "节点 {} 依赖了不存在的节点 {dep}",
                    node.node_key
                )));
            }
        }
    }

    // 无环（Kahn 拓扑排序）
    plan.topo_order()?;
    Ok(plan)
}

/// 校验计划节点锚定的资产 id 都存在于 `allowed`（服务层已按当前 `TargetScope` 过滤）。
///
/// 模型可能编造资产 id 或锚定范围外资产；不通过时由 planner 的修复重试让模型改写。
pub fn validate_asset_anchors(plan: &Plan, allowed: &[PlanAsset]) -> Result<(), PlanError> {
    if plan.nodes.iter().all(|node| node.asset_ids.is_empty()) {
        return Ok(());
    }
    let known: BTreeSet<&str> = allowed.iter().map(|asset| asset.id.as_str()).collect();
    for node in &plan.nodes {
        for asset_id in &node.asset_ids {
            if !known.contains(asset_id.as_str()) {
                return Err(PlanError::new(format!(
                    "节点 {} 锚定了不存在或不在当前授权范围内的资产 id「{asset_id}」：asset_ids 只能使用资产清单里的 id（当前可用 {} 个）",
                    node.node_key,
                    allowed.len()
                )));
            }
        }
    }
    Ok(())
}

impl Plan {
    /// 按 `node_key` 取节点。
    pub fn node(&self, key: &str) -> Option<&PlanNode> {
        self.nodes.iter().find(|node| node.node_key == key)
    }

    /// 拓扑序（同时用于无环校验）。同层节点按 key 升序。
    pub fn topo_order(&self) -> Result<Vec<String>, PlanError> {
        let mut indegree: BTreeMap<&str, usize> = BTreeMap::new();
        let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for node in &self.nodes {
            indegree.insert(node.node_key.as_str(), node.depends_on.len());
            for dep in &node.depends_on {
                children
                    .entry(dep.as_str())
                    .or_default()
                    .push(node.node_key.as_str());
            }
        }
        let mut queue: Vec<&str> = indegree
            .iter()
            .filter(|(_, degree)| **degree == 0)
            .map(|(key, _)| *key)
            .collect();
        // 按 key 降序排列，pop 取末尾 => 同层按 key 升序弹出
        queue.sort_unstable_by(|a, b| b.cmp(a));
        let mut order: Vec<String> = Vec::new();
        while let Some(key) = queue.pop() {
            order.push(key.to_string());
            if let Some(dependents) = children.get(key) {
                for dependent in dependents {
                    if let Some(degree) = indegree.get_mut(dependent) {
                        *degree = degree.saturating_sub(1);
                        if *degree == 0 {
                            queue.push(dependent);
                            queue.sort_unstable_by(|a, b| b.cmp(a));
                        }
                    }
                }
            }
        }
        if order.len() != self.nodes.len() {
            return Err(PlanError::new("计划存在依赖环"));
        }
        Ok(order)
    }

    /// 当前可以执行的节点（依赖全部 `Done` 且自己仍是 `Pending`）。
    pub fn ready_nodes(&self, statuses: &HashMap<String, NodeStatus>) -> Vec<&PlanNode> {
        let status_of = |key: &str| statuses.get(key).copied().unwrap_or(NodeStatus::Pending);
        self.nodes
            .iter()
            .filter(|node| status_of(&node.node_key) == NodeStatus::Pending)
            .filter(|node| {
                node.depends_on
                    .iter()
                    .all(|dep| status_of(dep) == NodeStatus::Done)
            })
            .collect()
    }

    /// 第一个可执行节点（按计划里的顺序）。
    pub fn first_ready(&self, statuses: &HashMap<String, NodeStatus>) -> Option<&PlanNode> {
        self.ready_nodes(statuses).into_iter().next()
    }

    /// 把依赖失败/跳过节点的 `Pending` 下游标记为 `Skipped`（向下游传播），返回新跳过的节点键。
    pub fn propagate_skips(&self, statuses: &mut HashMap<String, NodeStatus>) -> Vec<String> {
        let mut skipped = Vec::new();
        loop {
            let mut changed = false;
            let keys: Vec<String> = self.nodes.iter().map(|node| node.node_key.clone()).collect();
            for key in keys {
                let status = statuses.get(&key).copied().unwrap_or(NodeStatus::Pending);
                if status != NodeStatus::Pending {
                    continue;
                }
                let node = match self.node(&key) {
                    Some(node) => node,
                    None => continue,
                };
                let dep_blocked = node.depends_on.iter().any(|dep| {
                    matches!(
                        statuses.get(dep).copied().unwrap_or(NodeStatus::Pending),
                        NodeStatus::Failed | NodeStatus::Skipped
                    )
                });
                if dep_blocked {
                    statuses.insert(key.clone(), NodeStatus::Skipped);
                    skipped.push(key);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        skipped
    }

    /// 是否所有节点都已进入终态（`Done` / `Failed` / `Skipped`）。
    pub fn all_terminal(&self, statuses: &HashMap<String, NodeStatus>) -> bool {
        self.nodes.iter().all(|node| {
            statuses
                .get(&node.node_key)
                .copied()
                .unwrap_or(NodeStatus::Pending)
                .is_terminal()
        })
    }

    /// 有没有节点失败。
    pub fn failed_nodes(&self, statuses: &HashMap<String, NodeStatus>) -> Vec<&str> {
        self.nodes
            .iter()
            .filter(|node| statuses.get(&node.node_key).copied() == Some(NodeStatus::Failed))
            .map(|node| node.node_key.as_str())
            .collect()
    }

    /// 节点状态汇总计数：`(done, failed, skipped, pending_or_running)`。
    pub fn status_counts(
        &self,
        statuses: &HashMap<String, NodeStatus>,
    ) -> (usize, usize, usize, usize) {
        let mut done = 0;
        let mut failed = 0;
        let mut skipped = 0;
        let mut open = 0;
        for node in &self.nodes {
            match statuses
                .get(&node.node_key)
                .copied()
                .unwrap_or(NodeStatus::Pending)
            {
                NodeStatus::Done => done += 1,
                NodeStatus::Failed => failed += 1,
                NodeStatus::Skipped => skipped += 1,
                NodeStatus::Pending | NodeStatus::Running => open += 1,
            }
        }
        (done, failed, skipped, open)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn valid_plan() -> Plan {
        Plan {
            objective: "给服务加 /health".into(),
            analysis: Some("先看路由再加".into()),
            nodes: vec![
                PlanNode {
                    node_key: "T1".into(),
                    title: "看现有路由".into(),
                    depends_on: vec![],
                    tool_hint: None,
                    intent: None,
                    asset_ids: vec![],
                },
                PlanNode {
                    node_key: "T2".into(),
                    title: "加 /health".into(),
                    depends_on: vec!["T1".into()],
                    tool_hint: None,
                    intent: None,
                    asset_ids: vec![],
                },
            ],
        }
    }

    #[test]
    fn valid_plan_passes_and_topo_sorts() {
        let plan = parse_plan(valid_plan(), MAX_PLAN_NODES).unwrap();
        assert_eq!(plan.topo_order().unwrap(), vec!["T1", "T2"]);
        assert_eq!(plan.node("T2").unwrap().title, "加 /health");
    }

    #[test]
    fn empty_objective_or_nodes_are_rejected() {
        let mut plan = valid_plan();
        plan.objective = "   ".into();
        assert!(parse_plan(plan, MAX_PLAN_NODES).is_err());

        let mut plan = valid_plan();
        plan.nodes.clear();
        let error = parse_plan(plan, MAX_PLAN_NODES).unwrap_err();
        assert!(error.message.contains("至少需要一个节点"), "{error}");
    }

    #[test]
    fn legacy_kind_and_acceptance_fields_are_rejected() {
        let value = json!({
            "objective": "x",
            "nodes": [{"id": "T1", "title": "a", "kind": "check",
                       "acceptance": {"kind": "command", "command": "echo ok"}}]
        });
        assert!(
            serde_json::from_value::<Plan>(value).is_err(),
            "旧 kind/acceptance 字段应按严格 schema 拒绝"
        );
    }

    #[test]
    fn cycle_and_unknown_dep_and_self_dep_are_rejected() {
        let value = json!({"objective":"x","nodes":[
            {"id":"A","title":"a","depends_on":["B"]},
            {"id":"B","title":"b","depends_on":["A"]}
        ]});
        let plan: Plan = serde_json::from_value(value).unwrap();
        let error = parse_plan(plan, MAX_PLAN_NODES).unwrap_err();
        assert!(error.message.contains("依赖环"), "{error}");

        let value = json!({"objective":"x","nodes":[{"id":"A","title":"a","depends_on":["ghost"]}]});
        let plan: Plan = serde_json::from_value(value).unwrap();
        assert!(
            parse_plan(plan, MAX_PLAN_NODES)
                .unwrap_err()
                .message
                .contains("不存在")
        );

        let value = json!({"objective":"x","nodes":[{"id":"A","title":"a","depends_on":["A"]}]});
        let plan: Plan = serde_json::from_value(value).unwrap();
        assert!(
            parse_plan(plan, MAX_PLAN_NODES)
                .unwrap_err()
                .message
                .contains("依赖了自己")
        );
    }

    #[test]
    fn topo_order_same_level_is_ascending() {
        let value = json!({"objective":"x","nodes":[
            {"id":"T2","title":"two"},
            {"id":"T1","title":"one"},
            {"id":"T10","title":"ten"},
            {"id":"T3","title":"three","depends_on":["T1","T2"]}
        ]});
        let plan: Plan = serde_json::from_value(value).unwrap();
        let order = plan.topo_order().unwrap();
        let level: Vec<&str> = order
            .iter()
            .filter(|key| key.as_str() != "T3")
            .map(String::as_str)
            .collect();
        assert_eq!(level, vec!["T1", "T10", "T2"]);
        assert_eq!(order.last().map(String::as_str), Some("T3"));
    }

    #[test]
    fn node_limit_and_duplicate_keys_are_enforced() {
        let mut plan = valid_plan();
        plan.nodes[1].node_key = "T1".into();
        assert!(
            parse_plan(plan, MAX_PLAN_NODES)
                .unwrap_err()
                .message
                .contains("重复")
        );

        let mut plan = valid_plan();
        assert!(
            parse_plan(plan.clone(), 1)
                .unwrap_err()
                .message
                .contains("上限")
        );
        plan.nodes[1].node_key = "T2".into();
        assert!(parse_plan(plan, 2).is_ok());
    }

    #[test]
    fn intent_requires_hypothesis_and_verify_method() {
        let value = json!({"objective":"x","nodes":[
            {"id":"T1","title":"a","intent":{"hypothesis":"","verify_method":"x"}}
        ]});
        let plan: Plan = serde_json::from_value(value).unwrap();
        assert!(
            parse_plan(plan, MAX_PLAN_NODES)
                .unwrap_err()
                .message
                .contains("intent")
        );
    }

    #[test]
    fn anchor_validation_rejects_unknown_asset_ids() {
        let mut plan = valid_plan();
        plan.nodes[0].asset_ids = vec!["asset_order".into()];
        let assets = vec![PlanAsset {
            id: "asset_order".into(),
            kind: "endpoint".into(),
            value: "https://example.com/api/order".into(),
            label: "订单接口".into(),
        }];
        assert!(validate_asset_anchors(&plan, &assets).is_ok());
        assert!(
            validate_asset_anchors(&plan, &[])
                .unwrap_err()
                .message
                .contains("asset_order")
        );
    }

    #[test]
    fn skip_propagates_to_downstream_pending_nodes() {
        let value = json!({"objective":"x","nodes":[
            {"id":"T1","title":"a"},
            {"id":"T2","title":"b","depends_on":["T1"]},
            {"id":"T3","title":"c","depends_on":["T2"]},
            {"id":"T4","title":"d"}
        ]});
        let plan: Plan = serde_json::from_value(value).unwrap();
        let mut statuses = HashMap::new();
        statuses.insert("T1".to_string(), NodeStatus::Failed);
        let skipped = plan.propagate_skips(&mut statuses);
        assert_eq!(skipped, vec!["T2".to_string(), "T3".to_string()]);
        assert_eq!(statuses.get("T3"), Some(&NodeStatus::Skipped));
        assert_eq!(statuses.get("T4"), None);
        assert!(
            plan.ready_nodes(&statuses)
                .iter()
                .any(|n| n.node_key == "T4")
        );
        assert!(!plan.all_terminal(&statuses));
    }

    #[test]
    fn status_terminal_helpers() {
        assert!(NodeStatus::Done.is_terminal() && NodeStatus::Done.is_success());
        assert!(NodeStatus::Failed.is_terminal() && !NodeStatus::Failed.is_success());
        assert!(NodeStatus::Skipped.is_terminal() && !NodeStatus::Skipped.is_success());
        assert!(!NodeStatus::Pending.is_terminal());
        assert_eq!(NodeStatus::parse("skipped"), Some(NodeStatus::Skipped));
    }
}
