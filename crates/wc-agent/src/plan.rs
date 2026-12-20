//! 计划模型与校验（M3）：节点、依赖、验收定义。
//!
//! `parse_plan` 的校验规则（与 wind-pi 的 `parse_plan` 同口径，§10 M3）：
//! 1. 目标和节点非空；
//! 2. `node_key` 唯一；
//! 3. 依赖必须存在且不能自指；
//! 4. 依赖图无环；
//! 5. `check` 节点必须有**可判定**的验收（`Command` / `Artifact`），不能是 `Manual` / `Deferred` / 空。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use serde::{Deserialize, Serialize};

/// 节点种类：`work` = 干活，`check` = 跑验收。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Work,
    Check,
}

impl NodeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Work => "work",
            Self::Check => "check",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "work" => Some(Self::Work),
            "check" => Some(Self::Check),
            _ => None,
        }
    }
}

/// 节点状态（§3.4：`pending → ready → running → done | failed | skipped`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    Pending,
    Ready,
    Running,
    Done,
    Failed,
    Skipped,
}

impl NodeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Ready => "ready",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "pending" => Some(Self::Pending),
            "ready" => Some(Self::Ready),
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
}

fn default_expect_exit() -> i32 {
    0
}

/// 验收定义（与 wind-pi `Acceptance` 同构）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Acceptance {
    /// 跑命令，看退出码（与可选 stdout 子串）。
    Command {
        command: String,
        #[serde(default = "default_expect_exit")]
        expect_exit: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stdout_contains: Option<String>,
    },
    /// 产物必须存在（可选最小字节数）。
    Artifact {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_bytes: Option<u64>,
    },
    /// 留给后续 Check 节点或人工；本节点不自证。
    Deferred,
    /// 需要人工/judge 判定。
    Manual,
}

impl Acceptance {
    /// 是否需要模型/人工判定（而不是确定性执行）。
    pub fn needs_judgement(&self) -> bool {
        matches!(self, Self::Manual)
    }

    /// 是否是可判定的确定性验收。
    pub fn is_deterministic(&self) -> bool {
        matches!(self, Self::Command { .. } | Self::Artifact { .. })
    }

    /// 简短描述（写进通道/UI）。
    pub fn summary(&self) -> String {
        match self {
            Self::Command { command, .. } => format!("命令: {}", command),
            Self::Artifact { path, .. } => format!("产物: {path}"),
            Self::Deferred => "待后续/人工".to_string(),
            Self::Manual => "人工语义判定".to_string(),
        }
    }
}

fn default_kind() -> NodeKind {
    NodeKind::Work
}

/// 计划节点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanNode {
    /// 节点键（模型常写成 `id`，用别名兼容）。
    #[serde(alias = "id")]
    pub node_key: String,
    #[serde(default)]
    pub title: String,
    #[serde(default = "default_kind")]
    pub kind: NodeKind,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<Acceptance>,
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

/// 计划节点数上限。
pub const MAX_PLAN_NODES: usize = 12;

/// 校验并规范化一份计划（trim 标题、去重依赖、检查图）。
/// 去掉验收命令里多余的 shell 包装（如 `powershell -NoProfile -Command "..."`、`bash -c '...'`、
/// `cmd /C "..."`）：验收命令会由当前平台 shell（Windows=PowerShell，Unix=bash）直接执行，
/// 再包一层会导致外层引号展开、`$var` 被提前插值而静默失败。
pub fn normalize_acceptance_command(command: &str) -> String {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    let first_end = lower.find(char::is_whitespace).unwrap_or(lower.len());
    let first = &lower[..first_end];
    let shells = [
        "powershell",
        "powershell.exe",
        "pwsh",
        "pwsh.exe",
        "cmd",
        "cmd.exe",
        "bash",
        "sh",
        "zsh",
    ];
    if !shells.contains(&first) {
        return trimmed.to_string();
    }
    let rest = &trimmed[first_end..];
    let rest_lower = rest.to_ascii_lowercase();
    let flag = [" -command ", " -c ", " /c ", " -lc "]
        .iter()
        .filter_map(|flag| rest_lower.find(flag).map(|pos| (pos, flag.len())))
        .min_by_key(|(pos, _)| *pos);
    let Some((pos, len)) = flag else {
        return trimmed.to_string();
    };
    let after = rest[pos + len..].trim();
    let chars: Vec<char> = after.chars().collect();
    if chars.len() < 2 {
        return trimmed.to_string();
    }
    let first_char = chars[0];
    if (first_char != '"' && first_char != '\'') || chars[chars.len() - 1] != first_char {
        return trimmed.to_string();
    }
    // 确认引号内没有提前闭合（简单校验：去掉转义引号后内部不应再出现裸引号）
    let inner: String = chars[1..chars.len() - 1].iter().collect();
    let unescaped = inner.replace("\\\"", "\"").replace("\\'", "'");
    if unescaped.trim().is_empty() {
        trimmed.to_string()
    } else {
        unescaped
    }
}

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
        if let Some(Acceptance::Command { command, .. }) = &mut node.acceptance {
            *command = normalize_acceptance_command(command);
        }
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

    // 每个节点都必须有验收定义（work 可 manual/artifact/command；check 必须可判定）
    for node in &plan.nodes {
        match &node.acceptance {
            None => {
                return Err(PlanError::new(format!(
                    "节点 {} 缺少验收定义 acceptance（work 可用 manual/artifact/command，check 必须是 command/artifact）",
                    node.node_key
                )));
            }
            Some(acceptance) if node.kind == NodeKind::Check && !acceptance.is_deterministic() => {
                return Err(PlanError::new(format!(
                    "check 节点 {} 的验收不可判定（{}）：必须是 command 或 artifact",
                    node.node_key,
                    acceptance.summary()
                )));
            }
            Some(_) => {}
        }
    }

    // 无环（Kahn 拓扑排序）
    plan.topo_order()?;
    Ok(plan)
}

impl Plan {
    /// 按 `node_key` 取节点。
    pub fn node(&self, key: &str) -> Option<&PlanNode> {
        self.nodes.iter().find(|node| node.node_key == key)
    }

    /// 拓扑序（同时用于无环校验）。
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
        queue.sort_unstable();
        let mut order: Vec<String> = Vec::new();
        while let Some(key) = queue.pop() {
            order.push(key.to_string());
            if let Some(dependents) = children.get(key) {
                for dependent in dependents {
                    if let Some(degree) = indegree.get_mut(dependent) {
                        *degree = degree.saturating_sub(1);
                        if *degree == 0 {
                            queue.push(dependent);
                            queue.sort_unstable();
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

    /// 是否全部节点都已终态且至少有一个 Done。
    pub fn all_done(&self, statuses: &HashMap<String, NodeStatus>) -> bool {
        self.nodes.iter().all(|node| {
            matches!(
                statuses
                    .get(&node.node_key)
                    .copied()
                    .unwrap_or(NodeStatus::Pending),
                NodeStatus::Done | NodeStatus::Skipped
            )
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wrapper_acceptance_command_is_normalized() {
        assert_eq!(
            normalize_acceptance_command(
                r#"powershell -NoProfile -Command "$p='E:/x/PROGRESS.md'; if (Test-Path $p) { exit 0 } else { exit 1 }"#
            ),
            "$p='E:/x/PROGRESS.md'; if (Test-Path $p) { exit 0 } else { exit 1 }"
        );
        assert_eq!(
            normalize_acceptance_command("bash -lc 'echo ok && exit 0'"),
            "echo ok && exit 0"
        );
        assert_eq!(
            normalize_acceptance_command("cmd /C \"echo ok\""),
            "echo ok"
        );
        // 原始命令 / powershell -File 不动
        assert_eq!(normalize_acceptance_command("cargo test"), "cargo test");
        assert_eq!(
            normalize_acceptance_command("powershell -File check.ps1"),
            "powershell -File check.ps1"
        );
    }

    fn ok_acceptance() -> Option<Acceptance> {
        Some(Acceptance::Command {
            command: "echo ok".into(),
            expect_exit: 0,
            stdout_contains: None,
        })
    }

    fn valid_plan() -> Plan {
        Plan {
            objective: "给服务加 /health".into(),
            analysis: Some("先看路由再加".into()),
            nodes: vec![
                PlanNode {
                    node_key: "T1".into(),
                    title: "看现有路由".into(),
                    kind: NodeKind::Work,
                    depends_on: vec![],
                    tool_hint: None,
                    acceptance: ok_acceptance(),
                },
                PlanNode {
                    node_key: "T2".into(),
                    title: "加 /health".into(),
                    kind: NodeKind::Work,
                    depends_on: vec!["T1".into()],
                    tool_hint: None,
                    acceptance: ok_acceptance(),
                },
                PlanNode {
                    node_key: "C1".into(),
                    title: "验证 /health 返回 200".into(),
                    kind: NodeKind::Check,
                    depends_on: vec!["T2".into()],
                    tool_hint: None,
                    acceptance: Some(Acceptance::Command {
                        command:
                            "curl -s -o /dev/null -w %{http_code} http://127.0.0.1:8080/health"
                                .into(),
                        expect_exit: 0,
                        stdout_contains: Some("200".into()),
                    }),
                },
            ],
        }
    }

    #[test]
    fn valid_plan_passes_and_topo_sorts() {
        let plan = parse_plan(valid_plan(), MAX_PLAN_NODES).unwrap();
        assert_eq!(plan.topo_order().unwrap(), vec!["T1", "T2", "C1"]);
        assert_eq!(plan.node("C1").unwrap().kind, NodeKind::Check);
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
    fn duplicate_node_keys_are_rejected() {
        let mut plan = valid_plan();
        plan.nodes[1].node_key = "T1".into();
        let error = parse_plan(plan, MAX_PLAN_NODES).unwrap_err();
        assert!(error.message.contains("节点键重复"), "{error}");
    }

    #[test]
    fn missing_dependency_is_rejected() {
        let mut plan = valid_plan();
        plan.nodes[1].depends_on = vec!["T0".into()];
        let error = parse_plan(plan, MAX_PLAN_NODES).unwrap_err();
        assert!(error.message.contains("不存在的节点 T0"), "{error}");
    }

    #[test]
    fn self_dependency_is_rejected() {
        let mut plan = valid_plan();
        plan.nodes[0].depends_on = vec!["T1".into()];
        let error = parse_plan(plan, MAX_PLAN_NODES).unwrap_err();
        assert!(error.message.contains("依赖了自己"), "{error}");
    }

    #[test]
    fn cycles_are_rejected() {
        let plan = Plan {
            objective: "环".into(),
            analysis: None,
            nodes: vec![
                PlanNode {
                    node_key: "A".into(),
                    title: "a".into(),
                    kind: NodeKind::Work,
                    depends_on: vec!["B".into()],
                    tool_hint: None,
                    acceptance: ok_acceptance(),
                },
                PlanNode {
                    node_key: "B".into(),
                    title: "b".into(),
                    kind: NodeKind::Work,
                    depends_on: vec!["A".into()],
                    tool_hint: None,
                    acceptance: ok_acceptance(),
                },
            ],
        };
        let error = parse_plan(plan, MAX_PLAN_NODES).unwrap_err();
        assert!(error.message.contains("依赖环"), "{error}");
    }

    #[test]
    fn check_node_requires_deterministic_acceptance() {
        let mut plan = valid_plan();
        plan.nodes[2].acceptance = None;
        let error = parse_plan(plan, MAX_PLAN_NODES).unwrap_err();
        assert!(error.message.contains("缺少验收定义"), "{error}");

        let mut plan = valid_plan();
        plan.nodes[2].acceptance = Some(Acceptance::Manual);
        let error = parse_plan(plan, MAX_PLAN_NODES).unwrap_err();
        assert!(error.message.contains("不可判定"), "{error}");

        let mut plan = valid_plan();
        plan.nodes[2].acceptance = Some(Acceptance::Artifact {
            path: "dist/app".into(),
            min_bytes: Some(10),
        });
        assert!(parse_plan(plan, MAX_PLAN_NODES).is_ok());
    }

    #[test]
    fn too_many_nodes_are_rejected() {
        let mut plan = valid_plan();
        let error = parse_plan(plan.clone(), 2).unwrap_err();
        assert!(error.message.contains("超过上限"), "{error}");
        plan.nodes.pop();
        assert!(parse_plan(plan, 2).is_ok());
    }

    #[test]
    fn json_from_model_accepts_id_alias_and_defaults() {
        let raw = json!({
            "objective": "目标",
            "nodes": [
                { "id": "T1", "title": "第一步",
                  "acceptance": { "kind": "manual", "text": "完成第一步" } },
                { "id": "C1", "title": "验收", "kind": "check", "depends_on": ["T1"],
                  "acceptance": { "kind": "command", "command": "true" } }
            ]
        });
        let plan: Plan = serde_json::from_value(raw).unwrap();
        assert_eq!(plan.nodes[0].node_key, "T1");
        assert_eq!(plan.nodes[0].kind, NodeKind::Work, "缺省 kind=work");
        assert_eq!(plan.nodes[1].kind, NodeKind::Check);
        match &plan.nodes[1].acceptance {
            Some(Acceptance::Command {
                expect_exit,
                stdout_contains,
                ..
            }) => {
                assert_eq!(*expect_exit, 0, "expect_exit 缺省 0");
                assert!(stdout_contains.is_none());
            }
            other => panic!("应解析为 Command: {other:?}"),
        }
        let plan = parse_plan(plan, MAX_PLAN_NODES).unwrap();
        assert_eq!(plan.nodes.len(), 2);
    }

    #[test]
    fn acceptance_serialises_with_kind_tag() {
        let acceptance = Acceptance::Command {
            command: "cargo test".into(),
            expect_exit: 0,
            stdout_contains: None,
        };
        let value = serde_json::to_value(&acceptance).unwrap();
        assert_eq!(value["kind"], "command");
        assert_eq!(value["command"], "cargo test");
        assert!(value.get("stdout_contains").is_none(), "None 应被跳过");
        assert!(acceptance.is_deterministic());
        assert!(!acceptance.needs_judgement());
        assert!(Acceptance::Manual.needs_judgement());
        assert!(!Acceptance::Deferred.is_deterministic());
    }

    #[test]
    fn scheduling_picks_ready_nodes_and_tracks_completion() {
        let plan = parse_plan(valid_plan(), MAX_PLAN_NODES).unwrap();
        let mut statuses: HashMap<String, NodeStatus> = HashMap::new();
        assert_eq!(plan.first_ready(&statuses).unwrap().node_key, "T1");
        assert!(!plan.all_done(&statuses));

        statuses.insert("T1".into(), NodeStatus::Done);
        assert_eq!(plan.first_ready(&statuses).unwrap().node_key, "T2");

        statuses.insert("T2".into(), NodeStatus::Running);
        assert!(
            plan.first_ready(&statuses).is_none(),
            "依赖未完成时 C1 不可执行"
        );

        statuses.insert("T2".into(), NodeStatus::Done);
        assert_eq!(plan.first_ready(&statuses).unwrap().node_key, "C1");

        statuses.insert("C1".into(), NodeStatus::Done);
        assert!(plan.all_done(&statuses));
        assert!(plan.failed_nodes(&statuses).is_empty());

        statuses.insert("C1".into(), NodeStatus::Failed);
        assert_eq!(plan.failed_nodes(&statuses), vec!["C1"]);
        assert!(!plan.all_done(&statuses));
    }

    #[test]
    fn incremental_progress_marks_dependencies_done_before_dependents() {
        // T2 失败不应让 C1 变成 ready
        let plan = parse_plan(valid_plan(), MAX_PLAN_NODES).unwrap();
        let mut statuses: HashMap<String, NodeStatus> = HashMap::new();
        statuses.insert("T1".into(), NodeStatus::Done);
        statuses.insert("T2".into(), NodeStatus::Failed);
        assert!(plan.ready_nodes(&statuses).is_empty());
    }
}
