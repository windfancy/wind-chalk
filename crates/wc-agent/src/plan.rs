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
    /// 增量重规划废弃的节点（保留在计划里做审计，不再调度）。
    Superseded,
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
            Self::Superseded => "superseded",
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
            "superseded" => Some(Self::Superseded),
            _ => None,
        }
    }

    /// 是否已经结束（不再被调度）。
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Failed | Self::Skipped | Self::Superseded
        )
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
    /// 需要 judge 判定：必须带**可判定的判据**（0.1.1）。
    /// 没有判据的 manual 验收在 parse_plan 阶段即被拒绝，不会生成"无法判定"的节点。
    Manual {
        #[serde(default)]
        criteria: String,
    },
}

impl Acceptance {
    /// 是否需要 judge 判定（而不是确定性执行）。
    pub fn needs_judgement(&self) -> bool {
        matches!(self, Self::Manual { .. })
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
            Self::Manual { criteria } => format!("语义判定：{}", criteria),
        }
    }
}

fn default_kind() -> NodeKind {
    NodeKind::Work
}

/// 攻击意图（安全测试节点）：锚定资产上的攻击假设、验证方式与证据要求。
///
/// 通用工程节点可以不带；安全测试目标下由 planner 产出并随计划落库，
/// 执行节点指令与计划面板都会展示，评估与报告可据此核对「假设是否被验证」。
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

/// 当前宿主平台优先使用的 shell 工具名。
///
/// 约定（0.1.1）：Windows 一律 `powershell`，Linux/macOS 一律 `bash`。
/// 验收命令、执行器提示都以此为准，避免 planner 生成跨平台不兼容的命令。
pub fn shell_for_host() -> &'static str {
    if cfg!(windows) { "powershell" } else { "bash" }
}

/// 把 `/mnt/<drive>/path` 形式的 WSL 路径转成 Windows 盘符路径 `D:\path`。
fn convert_wsl_paths(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < chars.len() {
        if i + 5 <= chars.len()
            && chars[i] == '/'
            && chars[i + 1] == 'm'
            && chars[i + 2] == 'n'
            && chars[i + 3] == 't'
            && chars[i + 4] == '/'
            && i + 5 < chars.len()
            && chars[i + 5].is_ascii_alphabetic()
            && i + 6 < chars.len()
            && chars[i + 6] == '/'
        {
            out.push(chars[i + 5].to_ascii_uppercase());
            out.push_str(":\\");
            i += 7;
            while i < chars.len() {
                if chars[i] == '/' {
                    out.push('\\');
                } else {
                    out.push(chars[i]);
                }
                i += 1;
            }
            break;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// 按目标 shell 规范化验收命令，保证命令语法与执行工具一致。
///
/// - 先剥掉多余的 shell 包装（`powershell -Command "..."` / `bash -c '...'` 等），
///   避免外层展开 `$var` 或 `&&` 被错误解析；
/// - Windows/powershell：`&&` 改为 `;`，`/mnt/<d>/path` 改为 `<D>:\path`；
/// - Linux/bash：保留 `&&`，不改路径。
pub fn normalize_for_shell(command: &str, shell: &str) -> String {
    let base = normalize_acceptance_command(command);
    if shell == "powershell" {
        convert_wsl_paths(&base.replace("&&", ";"))
    } else {
        base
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
            *command = normalize_for_shell(command, shell_for_host());
            // Windows 下 `&&` 在 PowerShell 非法；转换后仍有说明藏在引号里，交回 planner 修重试。
            if cfg!(windows) && command.contains("&&") {
                return Err(PlanError::new(format!(
                    "节点 {} 的验收命令含 PowerShell 不支持的 &&：{}",
                    node.node_key, command
                )));
            }
        }
        // 0.1.1：manual 验收必须带可判定判据；无判据直接拒，让 planner 修复重试，
        // 而不是生成"无法判定"的节点再让 judge 判失败。
        if let Some(Acceptance::Manual { criteria }) = &mut node.acceptance {
            *criteria = criteria.trim().to_string();
            let chars = criteria.chars().count();
            if chars < 8 {
                return Err(PlanError::new(format!(
                    "节点 {} 的 manual 验收缺少可判定判据（需 ≥8 字符的具体条件，如\"报告含端口清单且 ≥200 字节\"）：{}",
                    node.node_key, criteria
                )));
            }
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

/// 增量重规划修订（planner 输出；只描述相对当前计划的增删改）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlanRevision {
    /// 为什么这样修订（必填）。
    #[serde(default)]
    pub reason: String,
    /// 当前未达成/未验证的方向（驱动修订）。
    #[serde(default)]
    pub gaps: Vec<String>,
    /// 要废弃的节点 id（不能是已完成/运行中节点）。
    #[serde(default)]
    pub drop: Vec<String>,
    /// 替换未完成节点定义（node_key 必须已存在）。
    #[serde(default)]
    pub modify: Vec<PlanNode>,
    /// 新增节点（node_key 不得与现有节点重复）。
    #[serde(default)]
    pub add: Vec<PlanNode>,
}

/// 应用修订后的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedRevision {
    /// 新计划：有效节点在前（含修改/新增），被废弃节点按原定义附在末尾（状态由调用方置 Superseded）。
    pub plan: Plan,
    pub gaps: Vec<String>,
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub dropped: Vec<String>,
}

/// 应用一份增量修订并校验结果计划（节点数上限 / 依赖存在无环 / 验收可判定 / 资产锚定）。
///
/// 规则：
/// - `reason` 必填；`drop` 只能废弃未完成节点（已完成/运行中节点不可废弃）；
/// - `modify` 只能替换未完成节点（同 `node_key`），会重置该节点定义；
/// - `add` 的 `node_key` 不能与现有节点（含被废弃节点）重复；
/// - 有效节点（未被废弃）必须通过 [`parse_plan`] 与 [`validate_asset_anchors`]：
///   任何有效节点不得依赖被废弃节点，不得成环，总数不超过 `max_nodes`；
/// - 被废弃节点保留原定义附在计划末尾，调用方负责把状态置为 `Superseded`。
pub fn apply_revision(
    plan: &Plan,
    statuses: &HashMap<String, NodeStatus>,
    revision: PlanRevision,
    max_nodes: usize,
    assets: &[PlanAsset],
) -> Result<AppliedRevision, PlanError> {
    let reason = revision.reason.trim().to_string();
    if reason.is_empty() {
        return Err(PlanError::new("重规划修订缺少 reason（必须说明为什么修订）"));
    }
    let mut gaps: Vec<String> = Vec::new();
    for gap in &revision.gaps {
        let gap = gap.trim().to_string();
        if !gap.is_empty() && !gaps.contains(&gap) {
            gaps.push(gap);
        }
    }

    let status_of = |key: &str| statuses.get(key).copied().unwrap_or(NodeStatus::Pending);
    let existing: BTreeSet<&str> = plan.nodes.iter().map(|node| node.node_key.as_str()).collect();
    if revision.drop.is_empty() && revision.modify.is_empty() && revision.add.is_empty() {
        return Err(PlanError::new(
            "重规划修订没有任何改动（drop / modify / add 至少需要一项）",
        ));
    }

    // drop：去重 + 存在性 + 只能废弃未完成节点
    let mut dropped: Vec<String> = Vec::new();
    for key in &revision.drop {
        let key = key.trim().to_string();
        if key.is_empty() || dropped.contains(&key) {
            continue;
        }
        if !existing.contains(key.as_str()) {
            return Err(PlanError::new(format!("修订要废弃的节点不存在: {key}")));
        }
        match status_of(&key) {
            NodeStatus::Done => {
                return Err(PlanError::new(format!(
                    "已完成节点 {key} 不能废弃（drop 只能用于未完成节点）"
                )));
            }
            NodeStatus::Running => {
                return Err(PlanError::new(format!(
                    "运行中节点 {key} 不能废弃（请在节点结束后再修订）"
                )));
            }
            _ => {}
        }
        dropped.push(key);
    }

    // modify：去重 + 存在性 + 只能修改未完成节点
    let mut modified_map: HashMap<String, PlanNode> = HashMap::new();
    for node in &revision.modify {
        let key = node.node_key.trim().to_string();
        if key.is_empty() {
            return Err(PlanError::new("modify 里的节点缺少 node_key/id"));
        }
        if !existing.contains(key.as_str()) {
            return Err(PlanError::new(format!(
                "modify 引用了不存在的节点 {key}（新节点请放 add）"
            )));
        }
        if dropped.contains(&key) {
            return Err(PlanError::new(format!("节点 {key} 不能同时 drop 和 modify")));
        }
        if modified_map.contains_key(&key) {
            return Err(PlanError::new(format!("modify 重复修改节点 {key}")));
        }
        match status_of(&key) {
            NodeStatus::Done => {
                return Err(PlanError::new(format!(
                    "已完成节点 {key} 不能修改（modify 只能用于未完成节点）"
                )));
            }
            NodeStatus::Running => {
                return Err(PlanError::new(format!(
                    "运行中节点 {key} 不能修改（请在节点结束后再修订）"
                )));
            }
            _ => {}
        }
        modified_map.insert(key, node.clone());
    }

    // add：id 不得与现有节点（含被废弃节点）重复、彼此不得重复
    let mut added_keys: BTreeSet<String> = BTreeSet::new();
    for node in &revision.add {
        let key = node.node_key.trim().to_string();
        if key.is_empty() {
            return Err(PlanError::new("add 里的节点缺少 node_key/id"));
        }
        if existing.contains(key.as_str()) {
            return Err(PlanError::new(format!(
                "add 的节点 id 与现有节点重复: {key}（修改现有节点请用 modify）"
            )));
        }
        if !added_keys.insert(key.clone()) {
            return Err(PlanError::new(format!("add 的节点 id 重复: {key}")));
        }
    }

    // 组装有效计划（不含被废弃节点）：保留/修改现有未废弃节点 + 追加新增节点
    let mut active_nodes: Vec<PlanNode> = Vec::new();
    for node in &plan.nodes {
        if dropped.contains(&node.node_key) {
            continue;
        }
        if let Some(replacement) = modified_map.get(&node.node_key) {
            let mut replacement = replacement.clone();
            replacement.node_key = node.node_key.clone();
            active_nodes.push(replacement);
        } else {
            active_nodes.push(node.clone());
        }
    }
    active_nodes.extend(revision.add.iter().cloned());

    let active = parse_plan(
        Plan {
            objective: plan.objective.clone(),
            analysis: plan.analysis.clone(),
            nodes: active_nodes,
        },
        max_nodes,
    )?;
    validate_asset_anchors(&active, assets)?;

    // 记录修改/新增（按规范化后的 key；保持顺序）
    let modified: Vec<String> = plan
        .nodes
        .iter()
        .filter(|node| modified_map.contains_key(&node.node_key))
        .map(|node| node.node_key.clone())
        .collect();
    let added: Vec<String> = active
        .nodes
        .iter()
        .filter(|node| added_keys.contains(&node.node_key))
        .map(|node| node.node_key.clone())
        .collect();

    // 被废弃节点按原定义附在末尾（状态由调用方置 Superseded）
    let superseded_nodes: Vec<PlanNode> = plan
        .nodes
        .iter()
        .filter(|node| dropped.contains(&node.node_key))
        .cloned()
        .collect();
    let mut nodes = active.nodes;
    nodes.extend(superseded_nodes);

    Ok(AppliedRevision {
        plan: Plan {
            objective: active.objective,
            analysis: active.analysis,
            nodes,
        },
        gaps,
        added,
        modified,
        dropped,
    })
}

/// 目标级验收判据快照：目标 + 每个 check 节点的验收要点（goal 评估与重规划用）。
pub fn goal_criteria(plan: &Plan) -> Vec<String> {
    let mut criteria = vec![format!("目标：{}", plan.objective)];
    for node in &plan.nodes {
        if node.kind == NodeKind::Check {
            criteria.push(format!(
                "check 节点 {}：{}（验收：{}）",
                node.node_key,
                node.title,
                node.acceptance
                    .as_ref()
                    .map(|acceptance| acceptance.summary())
                    .unwrap_or_else(|| "无".to_string())
            ));
        }
    }
    if criteria.len() == 1 {
        criteria.push("所有 work 节点通过验收且无失败节点".to_string());
    }
    criteria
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

    /// 是否全部节点都已终态且至少有一个 Done（Superseded 视为已废弃、不阻塞完成）。
    pub fn all_done(&self, statuses: &HashMap<String, NodeStatus>) -> bool {
        let status_of = |key: &str| statuses.get(key).copied().unwrap_or(NodeStatus::Pending);
        let mut has_done = false;
        for node in &self.nodes {
            match status_of(&node.node_key) {
                NodeStatus::Done => has_done = true,
                NodeStatus::Skipped | NodeStatus::Superseded => {}
                _ => return false,
            }
        }
        has_done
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
                "powershell -NoProfile -Command \"$p='E:/x/PROGRESS.md'; if (Test-Path $p) { exit 0 } else { exit 1 }\""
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
                    intent: None,
                    asset_ids: vec![],
                },
                PlanNode {
                    node_key: "T2".into(),
                    title: "加 /health".into(),
                    kind: NodeKind::Work,
                    depends_on: vec!["T1".into()],
                    tool_hint: None,
                    acceptance: ok_acceptance(),
                    intent: None,
                    asset_ids: vec![],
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
                    intent: None,
                    asset_ids: vec![],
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
                    intent: None,
                    asset_ids: vec![],
                },
                PlanNode {
                    node_key: "B".into(),
                    title: "b".into(),
                    kind: NodeKind::Work,
                    depends_on: vec!["A".into()],
                    tool_hint: None,
                    acceptance: ok_acceptance(),
                    intent: None,
                    asset_ids: vec![],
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
        plan.nodes[2].acceptance = Some(Acceptance::Manual {
            criteria: "报告包含端口清单且不少于200字节".into(),
        });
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
                  "acceptance": { "kind": "manual", "criteria": "完成第一步且产物不少于200字节" } },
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
        assert!(
            Acceptance::Manual {
                criteria: "报告包含端口清单且不少于200字节".into()
            }
            .needs_judgement()
        );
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

    #[test]
    fn shell_for_host_is_platform_specific() {
        let shell = shell_for_host();
        assert!(matches!(shell, "powershell" | "bash"));
        #[cfg(windows)]
        assert_eq!(shell, "powershell");
        #[cfg(not(windows))]
        assert_eq!(shell, "bash");
    }

    #[test]
    fn normalize_for_shell_powershell_converts_and_or_and_wsl_paths() {
        let out = normalize_for_shell(
            "cd /mnt/e/github/wind-chalk && git status && echo ok",
            "powershell",
        );
        assert!(!out.contains("&&"), "PowerShell 不接受 &&: {out}");
        assert!(!out.contains("/mnt/"), "WSL 路径未转换: {out}");
        assert!(
            out.contains("E:\\github\\wind-chalk"),
            "路径转换错误: {out}"
        );
        assert!(out.contains(';'), "应以 ; 分隔: {out}");
    }

    #[test]
    fn normalize_for_shell_bash_keeps_and_or_and_paths() {
        let out = normalize_for_shell("cd /home/x && git status", "bash");
        assert_eq!(out, "cd /home/x && git status");
    }

    #[test]
    fn normalize_for_shell_unwraps_nested_shell() {
        let out = normalize_for_shell(
            "powershell -NoProfile -Command \"Write-Output 'ok'\"",
            "powershell",
        );
        assert_eq!(out, "Write-Output 'ok'", "应剥掉外层 shell: {out}");
    }

    #[test]
    fn intent_and_asset_anchors_parse_normalize_and_validate() {
        let raw = json!({
            "objective": "验证 IDOR",
            "nodes": [
                { "id": "T1", "title": "三视角对比 /api/order",
                  "intent": {
                    "hypothesis": "  低权用户可读取他人订单  ",
                    "vuln_class": "IDOR",
                    "verify_method": "用低权 token 重放 /api/order/1001 对比响应",
                    "evidence_required": "三视角请求与响应原文",
                    "severity": "HIGH"
                  },
                  "asset_ids": ["asset_1", " asset_1 ", "", "asset_2"],
                  "acceptance": { "kind": "manual", "criteria": "对比结果有明确越权证据且不少于20字节" } }
            ]
        });
        let plan: Plan = serde_json::from_value(raw).unwrap();
        let plan = parse_plan(plan, MAX_PLAN_NODES).unwrap();
        let node = &plan.nodes[0];
        let intent = node.intent.as_ref().unwrap();
        assert_eq!(intent.hypothesis, "低权用户可读取他人订单");
        assert_eq!(intent.vuln_class, "IDOR");
        assert_eq!(intent.severity.as_deref(), Some("high"));
        assert_eq!(
            node.asset_ids,
            vec!["asset_1".to_string(), "asset_2".to_string()]
        );
        assert!(intent.summary().contains("假设："));
        assert!(intent.summary().contains("验证："));

        let only_one = vec![PlanAsset {
            id: "asset_1".into(),
            kind: "endpoint".into(),
            value: "https://example.com/api/order".into(),
            label: String::new(),
        }];
        let error = validate_asset_anchors(&plan, &only_one).unwrap_err();
        assert!(error.message.contains("asset_2"), "{error}");
        assert!(error.message.contains("授权范围"), "{error}");

        let both = vec![
            PlanAsset {
                id: "asset_1".into(),
                kind: "endpoint".into(),
                value: "https://example.com/api/order".into(),
                label: String::new(),
            },
            PlanAsset {
                id: "asset_2".into(),
                kind: "endpoint".into(),
                value: "https://example.com/api/user".into(),
                label: String::new(),
            },
        ];
        assert!(validate_asset_anchors(&plan, &both).is_ok());
    }

    #[test]
    fn intent_without_hypothesis_or_verify_method_is_rejected() {
        let mut plan = valid_plan();
        plan.nodes[0].intent = Some(AttackIntent {
            hypothesis: "  ".into(),
            vuln_class: "sqli".into(),
            verify_method: "布尔盲注对比".into(),
            evidence_required: "响应差异".into(),
            severity: None,
        });
        let error = parse_plan(plan, MAX_PLAN_NODES).unwrap_err();
        assert!(error.message.contains("缺少攻击假设"), "{error}");

        let mut plan = valid_plan();
        plan.nodes[0].intent = Some(AttackIntent {
            hypothesis: "登录接口存在 SQL 注入".into(),
            vuln_class: "sqli".into(),
            verify_method: " ".into(),
            evidence_required: "响应差异".into(),
            severity: None,
        });
        let error = parse_plan(plan, MAX_PLAN_NODES).unwrap_err();
        assert!(error.message.contains("缺少攻击假设"), "{error}");
    }

    #[test]
    fn anchors_without_allowed_assets_are_rejected() {
        let mut plan = valid_plan();
        plan.nodes[0].asset_ids = vec!["asset_ghost".into()];
        let error = validate_asset_anchors(&plan, &[]).unwrap_err();
        assert!(error.message.contains("asset_ghost"), "{error}");
    }

    #[test]
    fn apply_revision_keeps_done_drops_failed_and_adds_nodes() {
        let plan = parse_plan(valid_plan(), MAX_PLAN_NODES).unwrap();
        let mut statuses = HashMap::new();
        statuses.insert("T1".to_string(), NodeStatus::Done);
        statuses.insert("T2".to_string(), NodeStatus::Failed);
        let revision = PlanRevision {
            reason: "T2 失败，改用新方案".into(),
            gaps: vec![
                "节点 T2 失败".into(),
                "  ".into(),
                "节点 T2 失败".into(),
            ],
            drop: vec!["T2".into(), "C1".into()],
            modify: vec![],
            add: vec![PlanNode {
                node_key: "T3".into(),
                title: "新方案".into(),
                kind: NodeKind::Work,
                depends_on: vec!["T1".into()],
                tool_hint: None,
                acceptance: ok_acceptance(),
                intent: None,
                asset_ids: vec![],
            }],
        };
        let applied = apply_revision(&plan, &statuses, revision, MAX_PLAN_NODES, &[]).unwrap();
        assert_eq!(
            applied.dropped,
            vec!["T2".to_string(), "C1".to_string()]
        );
        assert_eq!(applied.added, vec!["T3".to_string()]);
        assert!(applied.modified.is_empty());
        assert_eq!(applied.gaps, vec!["节点 T2 失败".to_string()]);
        let active: Vec<&str> = applied
            .plan
            .nodes
            .iter()
            .map(|node| node.node_key.as_str())
            .collect();
        assert_eq!(
            active,
            vec!["T1", "T3", "T2", "C1"],
            "有效节点在前，被废弃节点附在末尾"
        );
    }

    #[test]
    fn apply_revision_modifies_unfinished_node_definition() {
        let plan = parse_plan(valid_plan(), MAX_PLAN_NODES).unwrap();
        let mut statuses = HashMap::new();
        statuses.insert("T1".to_string(), NodeStatus::Done);
        statuses.insert("T2".to_string(), NodeStatus::Failed);
        let modified = PlanNode {
            node_key: "T2".into(),
            title: "加 /health（修正命令）".into(),
            kind: NodeKind::Work,
            depends_on: vec!["T1".into()],
            tool_hint: Some("powershell".into()),
            acceptance: Some(Acceptance::Command {
                command: "echo ok".into(),
                expect_exit: 0,
                stdout_contains: None,
            }),
            intent: Some(AttackIntent {
                hypothesis: "接口缺失".into(),
                vuln_class: "misconfig".into(),
                verify_method: "访问 /health 返回 200".into(),
                evidence_required: "响应".into(),
                severity: None,
            }),
            asset_ids: vec![],
        };
        let applied = apply_revision(
            &plan,
            &statuses,
            PlanRevision {
                reason: "修正验收".into(),
                modify: vec![modified],
                ..Default::default()
            },
            MAX_PLAN_NODES,
            &[],
        )
        .unwrap();
        assert_eq!(applied.modified, vec!["T2".to_string()]);
        let node = applied.plan.node("T2").unwrap();
        assert!(node.title.contains("修正命令"));
        assert!(node.intent.is_some());
        assert_eq!(node.tool_hint.as_deref(), Some("powershell"));
    }

    #[test]
    fn apply_revision_rejects_invalid_changes() {
        let plan = parse_plan(valid_plan(), MAX_PLAN_NODES).unwrap();
        let mut statuses = HashMap::new();
        statuses.insert("T1".to_string(), NodeStatus::Done);
        statuses.insert("T2".to_string(), NodeStatus::Failed);

        let error = apply_revision(
            &plan,
            &statuses,
            PlanRevision {
                reason: "x".into(),
                drop: vec!["T1".into()],
                ..Default::default()
            },
            MAX_PLAN_NODES,
            &[],
        )
        .unwrap_err();
        assert!(error.message.contains("已完成节点 T1 不能废弃"), "{error}");

        let error = apply_revision(
            &plan,
            &statuses,
            PlanRevision {
                reason: "x".into(),
                drop: vec!["T2".into()],
                ..Default::default()
            },
            MAX_PLAN_NODES,
            &[],
        )
        .unwrap_err();
        assert!(error.message.contains("依赖了不存在的节点 T2"), "{error}");

        let duplicate = PlanNode {
            node_key: "T1".into(),
            title: "重复".into(),
            kind: NodeKind::Work,
            depends_on: vec![],
            tool_hint: None,
            acceptance: ok_acceptance(),
            intent: None,
            asset_ids: vec![],
        };
        let error = apply_revision(
            &plan,
            &statuses,
            PlanRevision {
                reason: "x".into(),
                add: vec![duplicate],
                ..Default::default()
            },
            MAX_PLAN_NODES,
            &[],
        )
        .unwrap_err();
        assert!(error.message.contains("重复"), "{error}");

        let error = apply_revision(
            &plan,
            &statuses,
            PlanRevision::default(),
            MAX_PLAN_NODES,
            &[],
        )
        .unwrap_err();
        assert!(error.message.contains("缺少 reason"), "{error}");

        let error = apply_revision(
            &plan,
            &statuses,
            PlanRevision {
                reason: "没有改动".into(),
                ..Default::default()
            },
            MAX_PLAN_NODES,
            &[],
        )
        .unwrap_err();
        assert!(error.message.contains("没有任何改动"), "{error}");

        let bad_anchor = PlanNode {
            node_key: "T9".into(),
            title: "越权锚定".into(),
            kind: NodeKind::Work,
            depends_on: vec![],
            tool_hint: None,
            acceptance: ok_acceptance(),
            intent: None,
            asset_ids: vec!["asset_ghost".into()],
        };
        let mut statuses2 = statuses.clone();
        statuses2.insert("C1".to_string(), NodeStatus::Superseded);
        let error = apply_revision(
            &plan,
            &statuses2,
            PlanRevision {
                reason: "x".into(),
                drop: vec!["T2".into(), "C1".into()],
                add: vec![bad_anchor],
                ..Default::default()
            },
            MAX_PLAN_NODES,
            &[],
        )
        .unwrap_err();
        assert!(error.message.contains("asset_ghost"), "{error}");
    }

    #[test]
    fn goal_criteria_lists_check_nodes() {
        let plan = parse_plan(valid_plan(), MAX_PLAN_NODES).unwrap();
        let criteria = goal_criteria(&plan);
        assert!(criteria[0].contains("给服务加 /health"));
        assert!(criteria.iter().any(|item| item.contains("check 节点 C1")));
    }
}
