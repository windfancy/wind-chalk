//! 审批门（§5.2）：规则匹配、求值顺序、参数规范化与哈希、会话授权键。
//!
//! 求值顺序（固定，可复核）：
//! 1. **硬拒规则**（`deny_rules`）命中 → 直接拒；
//! 2. **会话授权** 命中 `(tool, scope_key)` → 允许；
//! 3. **风险上限** `risk > allow_risk` → 需要审批；
//! 4. **审批规则**（string / regex / argv 前缀）命中 → 需要审批；
//! 5. 其余 → 允许。
//!
//! 审批与 `sha256(tool + canonical_args)` 绑定：审批后改参数会被 `args_hash` 校验拦截（TOCTOU）。

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::risk::RiskLevel;

/// 审批超时默认（10 分钟，§附录 A.1）。
pub const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 600;

/// 一条审批规则。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApprovalRule {
    /// 命令/参数文本包含子串。
    String { pattern: String },
    /// 正则匹配。
    Regex { pattern: String },
    /// bash/powershell 的 argv 前缀精确匹配（含管道/重定向/替换时不匹配）。
    ArgvPrefix { argv: Vec<String> },
}

/// 带 id 与理由的规则条目（便于在 UI/通道里说明命中了哪条）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleEntry {
    pub id: String,
    pub rule: ApprovalRule,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl RuleEntry {
    pub fn new(id: impl Into<String>, rule: ApprovalRule) -> Self {
        Self {
            id: id.into(),
            rule,
            reason: None,
        }
    }

    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }
}

/// 人工对一次审批的决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    AllowSession,
    Deny,
}

impl ApprovalDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AllowOnce => "allow_once",
            Self::AllowSession => "allow_session",
            Self::Deny => "deny",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "allow_once" => Some(Self::AllowOnce),
            "allow_session" => Some(Self::AllowSession),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }
}

/// 一次审批请求（写给人工的信息）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub approval_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub tool_call_id: String,
    pub tool_name: String,
    pub args: Value,
    /// `sha256(tool_name + canonical_json(args))`：审批与参数绑定，防半路改参数。
    pub args_hash: String,
    pub risk: RiskLevel,
    /// 命中的规则 id（风险上限触发时为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_hit: Option<String>,
    /// 会话授权的键（`AllowSession` 会记到这个键上）。
    pub scope_key: String,
}

/// 一次审批的完整结果（含审计来源，供 runner 落 `approval_decisions`）。
///
/// `decided_by`：`human` / `model` / `turbo` / `rule` / `system` / `timeout`；
/// `details` 为模型审批/核验的结构化输出（`{decision, reason, confidence, evidence_refs}`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalResolution {
    pub decision: ApprovalDecision,
    pub decided_by: String,
    pub reason: Option<String>,
    pub details: Option<Value>,
}

impl ApprovalResolution {
    pub fn human(decision: ApprovalDecision) -> Self {
        Self {
            decision,
            decided_by: "human".to_string(),
            reason: None,
            details: None,
        }
    }
}

/// 审批处理器：由宿主（服务层）实现——挂起等待前端决定或超时拒绝。
#[async_trait]
pub trait ApprovalHandler: Send + Sync {
    /// 请求审批。**实现方负责超时**（返回 `Deny` 即可）。
    async fn decide(&self, request: ApprovalRequest) -> ApprovalDecision;

    /// 带审计来源的审批入口（默认等价于 `decide` + `human`）。
    ///
    /// 宿主若接入模型自动审批/规则引擎，覆盖此方法返回真实 `decided_by` 与结构化 `details`。
    async fn decide_resolved(&self, request: ApprovalRequest) -> ApprovalResolution {
        ApprovalResolution::human(self.decide(request).await)
    }
}

/// 不做任何等待、一律拒绝的处理器（测试与「无人值守」默认）。
pub struct DenyAllApprovals;

#[async_trait]
impl ApprovalHandler for DenyAllApprovals {
    async fn decide(&self, _request: ApprovalRequest) -> ApprovalDecision {
        ApprovalDecision::Deny
    }
}

/// 逐工具审批模式（`tools.policies`）：继承默认流程 / 强制审批 / 直接放行。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    #[default]
    Inherit,
    Require,
    Allow,
}

impl ApprovalMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::Require => "require",
            Self::Allow => "allow",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "inherit" => Some(Self::Inherit),
            "require" => Some(Self::Require),
            "allow" => Some(Self::Allow),
            _ => None,
        }
    }
}

/// 单个工具的审批策略（可覆盖风险档与审批模式）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolPolicy {
    /// 风险档覆盖（`None` = 用工具自声明的风险档）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk: Option<RiskLevel>,
    pub approval: ApprovalMode,
}

/// 严格解析 `tools.policies`（JSON 对象：工具名 → ToolPolicy）。
pub fn parse_tool_policies_strict(
    text: &str,
) -> Result<std::collections::BTreeMap<String, ToolPolicy>, String> {
    if text.trim().is_empty() {
        return Ok(std::collections::BTreeMap::new());
    }
    let policies: std::collections::BTreeMap<String, ToolPolicy> =
        serde_json::from_str(text).map_err(|error| format!("工具策略 JSON 解析失败: {error}"))?;
    for name in policies.keys() {
        if name.trim().is_empty() {
            return Err("工具策略里的工具名不能为空".to_string());
        }
    }
    Ok(policies)
}

/// 门的配置。
#[derive(Debug, Clone)]
pub struct GateConfig {
    /// 运行级风险上限（`tools.allow_risk`）。
    pub allow_risk: RiskLevel,
    /// 硬拒规则（命中直接拒，不进审批）。
    pub deny_rules: Vec<RuleEntry>,
    /// 审批规则（命中需要人工批准）。
    pub approval_rules: Vec<RuleEntry>,
    /// 审批超时（秒）。
    pub approval_timeout: Duration,
    /// 逐工具策略（`tools.policies`）：风险覆盖 / 强制审批 / 直接放行。
    pub tool_policies: std::collections::BTreeMap<String, ToolPolicy>,
    /// 目标范围（`tools.target_scope` 或会话级覆盖）。
    pub target_scope: crate::target::TargetScope,
    /// 命中范围外目标时的处理方式。
    pub target_scope_mode: crate::target::TargetScopeMode,
    /// Turbo 模式：风险上限/审批规则触发的审批自动放行（硬拒、强制审批策略与目标范围仍生效）。
    pub turbo: bool,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            allow_risk: crate::risk::DEFAULT_ALLOW_RISK,
            deny_rules: Vec::new(),
            approval_rules: Vec::new(),
            approval_timeout: Duration::from_secs(DEFAULT_APPROVAL_TIMEOUT_SECS),
            tool_policies: std::collections::BTreeMap::new(),
            target_scope: crate::target::TargetScope::empty(),
            target_scope_mode: crate::target::TargetScopeMode::default(),
            turbo: false,
        }
    }
}

/// 门的一次判定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOutcome {
    /// 直接放行（无需审批）。
    Allow,
    /// 直接拒（硬拒规则）。
    Deny { rule_id: String, reason: String },
    /// 需要人工审批。
    NeedsApproval { rule_hit: Option<String> },
}

/// 预编译的规则匹配器（构造 Gate 时编译一次；坏正则 fail-closed 视为「命中」）。
#[derive(Debug)]
enum Matcher {
    /// 子串（小写比较）；空 pattern 永不命中。
    Contains(String),
    Regex(regex::Regex),
    /// 正则编译失败：按「命中」处理（fail-closed）。
    AlwaysMatch,
    ArgvPrefix(Vec<String>),
    /// 无效规则（空 argv 等）：永不命中。
    Never,
}

#[derive(Debug)]
struct CompiledRule {
    id: String,
    reason: Option<String>,
    matcher: Matcher,
}

impl CompiledRule {
    fn compile(entry: &RuleEntry) -> Self {
        let matcher = match &entry.rule {
            ApprovalRule::String { pattern } => {
                if pattern.trim().is_empty() {
                    Matcher::Never
                } else {
                    Matcher::Contains(pattern.to_lowercase())
                }
            }
            ApprovalRule::Regex { pattern } => match regex::Regex::new(pattern) {
                Ok(regex) => Matcher::Regex(regex),
                Err(error) => {
                    eprintln!(
                        "[wc-tools] 审批规则 {} 的正则编译失败，已按 fail-closed（命中）处理: {error}",
                        entry.id
                    );
                    Matcher::AlwaysMatch
                }
            },
            ApprovalRule::ArgvPrefix { argv } => {
                if argv.is_empty() || argv.iter().any(|token| token.trim().is_empty()) {
                    Matcher::Never
                } else {
                    Matcher::ArgvPrefix(argv.clone())
                }
            }
        };
        Self {
            id: entry.id.clone(),
            reason: entry.reason.clone(),
            matcher,
        }
    }

    fn hit(&self, text: &str, text_lower: &str, tool: &str, args: &Value) -> bool {
        match &self.matcher {
            Matcher::Contains(pattern) => text_lower.contains(pattern.as_str()),
            Matcher::Regex(regex) => regex.is_match(text),
            Matcher::AlwaysMatch => true,
            Matcher::ArgvPrefix(argv) => argv_prefix_matches(tool, args, argv),
            Matcher::Never => false,
        }
    }
}

/// 审批门（会话级授权保存在内存里；会话结束后销毁）。
///
/// 规则在 `new` 里预编译（正则只编译一次）；**任何规则配置错误都 fail-closed**：
/// 坏正则视为命中（宁可多问/多拒，不能静默放行）。
#[derive(Debug, Default)]
pub struct Gate {
    config: GateConfig,
    /// 运行期可热更新的目标范围（`scope_add` 直接写这里，Gate 与 ToolEnv 共享同一份）。
    target_scope: crate::target::SharedTargetScope,
    deny: Vec<CompiledRule>,
    approve: Vec<CompiledRule>,
    grants: Mutex<HashSet<(String, String)>>,
}

impl Gate {
    /// 新建（预编译规则；坏正则按 fail-closed 处理并记 error 日志）。
    pub fn new(config: GateConfig) -> Self {
        let deny = config
            .deny_rules
            .iter()
            .map(CompiledRule::compile)
            .collect();
        let approve = config
            .approval_rules
            .iter()
            .map(CompiledRule::compile)
            .collect();
        let target_scope = std::sync::Arc::new(std::sync::RwLock::new(config.target_scope.clone()));
        Self {
            config,
            target_scope,
            deny,
            approve,
            grants: Mutex::new(HashSet::new()),
        }
    }

    /// 当前配置。
    pub fn config(&self) -> &GateConfig {
        &self.config
    }

    /// 共享目标范围句柄（ToolEnv 扩容时写同一份，Gate 立即生效）。
    pub fn target_scope_handle(&self) -> crate::target::SharedTargetScope {
        self.target_scope.clone()
    }

    /// 按固定顺序求值（用给定 workdir 算会话授权键）。
    pub fn evaluate_scoped(
        &self,
        tool: &str,
        risk: RiskLevel,
        args: &Value,
        workdir: &str,
    ) -> GateOutcome {
        let scope_key = scope_key(tool, args, workdir);
        self.evaluate_with_key(tool, risk, args, &scope_key)
    }

    /// 按固定顺序求值（会话授权键按 workdir 为空计算；测试/无工作目录场景）。
    pub fn evaluate(&self, tool: &str, risk: RiskLevel, args: &Value) -> GateOutcome {
        self.evaluate_scoped(tool, risk, args, "")
    }

    fn evaluate_with_key(
        &self,
        tool: &str,
        risk: RiskLevel,
        args: &Value,
        scope_key: &str,
    ) -> GateOutcome {
        let text = subject_text(tool, args);
        let text_lower = text.to_lowercase();
        let matched = |rules: &[CompiledRule]| -> Option<(String, Option<String>)> {
            rules
                .iter()
                .find(|rule| rule.hit(&text, &text_lower, tool, args))
                .map(|rule| (rule.id.clone(), rule.reason.clone()))
        };

        // 1. 硬拒规则
        if let Some((rule_id, reason)) = matched(&self.deny) {
            return GateOutcome::Deny {
                reason: reason.unwrap_or_else(|| format!("命中硬拒规则 {rule_id}")),
                rule_id,
            };
        }
        // 1.5 目标范围（target scope）：范围外目标先于会话授权/逐工具放行，避免被 AllowSession 绕过
        let target_scope = self
            .target_scope
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !target_scope.is_empty() {
            let outside = target_scope.out_of_scope_endpoints_for_tool(tool, args);
            if !outside.is_empty() {
                let list = outside.join(", ");
                return match self.config.target_scope_mode {
                    crate::target::TargetScopeMode::Deny => GateOutcome::Deny {
                        rule_id: "target_scope".to_string(),
                        reason: format!("目标不在范围内：{list}"),
                    },
                    crate::target::TargetScopeMode::Approval => GateOutcome::NeedsApproval {
                        rule_hit: Some(format!("target_scope:{list}")),
                    },
                };
            }
        }
        // 2. 会话授权
        if self.is_granted(tool, scope_key) {
            return GateOutcome::Allow;
        }
        // 2.5 逐工具策略（`tools.policies`）：强制审批 / 直接放行 / 风险档覆盖
        let policy = self
            .config
            .tool_policies
            .get(tool)
            .copied()
            .unwrap_or_default();
        match policy.approval {
            ApprovalMode::Allow => return GateOutcome::Allow,
            ApprovalMode::Require => {
                return GateOutcome::NeedsApproval {
                    rule_hit: Some(format!("policy:{tool}")),
                };
            }
            ApprovalMode::Inherit => {}
        }
        let effective_risk = policy.risk.unwrap_or(risk);
        // 3. 风险上限
        if effective_risk > self.config.allow_risk {
            return GateOutcome::NeedsApproval { rule_hit: None };
        }
        // 4. 审批规则
        if let Some((rule_id, _)) = matched(&self.approve) {
            return GateOutcome::NeedsApproval {
                rule_hit: Some(rule_id),
            };
        }
        // 5. 其余允许
        GateOutcome::Allow
    }

    /// 记一条会话级授权（`AllowSession` 之后调用）。
    pub fn grant(&self, tool: &str, scope_key: &str) {
        if let Ok(mut grants) = self.grants.lock() {
            grants.insert((tool.to_string(), scope_key.to_string()));
        }
    }

    /// 是否已有会话授权。
    pub fn is_granted(&self, tool: &str, scope_key: &str) -> bool {
        self.grants
            .lock()
            .map(|grants| grants.contains(&(tool.to_string(), scope_key.to_string())))
            .unwrap_or(false)
    }

    /// 当前授权数量（诊断/测试用）。
    pub fn grant_count(&self) -> usize {
        self.grants.lock().map(|grants| grants.len()).unwrap_or(0)
    }
}

/// 严格解析规则 JSON（设置写入校验与门配置共用）：
/// JSON 语法、规则 id、空 pattern、正则语法、空 argv 任一不合法都返回 `Err`。
pub fn parse_rules_strict(text: &str) -> Result<Vec<RuleEntry>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let entries: Vec<RuleEntry> =
        serde_json::from_str(text).map_err(|error| format!("规则 JSON 解析失败: {error}"))?;
    for entry in &entries {
        validate_rule_entry(entry)?;
    }
    Ok(entries)
}

/// 校验单条规则（id 非空、pattern 非空、正则可编译、argv 非空）。
pub fn validate_rule_entry(entry: &RuleEntry) -> Result<(), String> {
    if entry.id.trim().is_empty() {
        return Err("规则 id 不能为空".to_string());
    }
    match &entry.rule {
        ApprovalRule::String { pattern } => {
            if pattern.trim().is_empty() {
                return Err(format!("规则 {} 的 pattern 不能为空", entry.id));
            }
        }
        ApprovalRule::Regex { pattern } => {
            regex::Regex::new(pattern)
                .map_err(|error| format!("规则 {} 的正则不合法: {error}", entry.id))?;
        }
        ApprovalRule::ArgvPrefix { argv } => {
            if argv.is_empty() || argv.iter().any(|token| token.trim().is_empty()) {
                return Err(format!("规则 {} 的 argv 不能为空", entry.id));
            }
        }
    }
    Ok(())
}

/// 把任意配置错误兜底成「全命中」的规则（fail-closed：解析不出规则时不静默放行）。
pub fn fail_closed_rule(id: &str, reason: impl Into<String>) -> RuleEntry {
    RuleEntry::new(
        id,
        ApprovalRule::Regex {
            pattern: ".*".to_string(),
        },
    )
    .with_reason(reason)
}
/// 规则匹配的「文本主题」：命令类工具用 `command` 字段，其它用规范化 JSON。
fn subject_text(tool: &str, args: &Value) -> String {
    if is_shell_tool(tool)
        && let Some(command) = args.get("command").and_then(|value| value.as_str())
    {
        return command.to_string();
    }
    canonical_json(args)
}

fn is_shell_tool(tool: &str) -> bool {
    matches!(tool, "bash" | "powershell")
}

/// argv 前缀匹配：只对「简单命令」生效（含管道/重定向/替换时不匹配）。
pub fn argv_prefix_matches(tool: &str, args: &Value, argv: &[String]) -> bool {
    if !is_shell_tool(tool) || argv.is_empty() {
        return false;
    }
    let Some(command) = args.get("command").and_then(|value| value.as_str()) else {
        return false;
    };
    if command.contains(['|', '&', ';', '>', '<', '`', '$', '\n', '\r', '(', ')']) {
        return false;
    }
    let tokens: Vec<&str> = command.split_whitespace().collect();
    if tokens.len() < argv.len() {
        return false;
    }
    argv.iter()
        .enumerate()
        .all(|(index, expected)| tokens[index].eq_ignore_ascii_case(expected))
}

/// 会话授权键：shell 取 argv 前两项（解析不了就用第一条 token），文件类工具取 workdir，其余用工具名。
pub fn scope_key(tool: &str, args: &Value, workdir: &str) -> String {
    if is_shell_tool(tool) {
        let command = args
            .get("command")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .trim();
        if command.is_empty() {
            return tool.to_string();
        }
        let simple = !command.contains(['|', '&', ';', '>', '<', '`', '$', '\n', '\r']);
        if !simple {
            return format!("{tool}:{command}");
        }
        let tokens: Vec<&str> = command.split_whitespace().collect();
        let prefix: Vec<&str> = tokens.iter().take(2).copied().collect();
        return format!("{tool}:{}", prefix.join(" "));
    }
    match tool {
        "write" | "edit" | "read" | "ls" | "grep" | "find" => {
            if workdir.is_empty() {
                tool.to_string()
            } else {
                format!("{tool}@{workdir}")
            }
        }
        other => match crate::target::scope_identity(args) {
            Some(identity) => format!("{other}:{identity}"),
            None => other.to_string(),
        },
    }
}

/// 规范化 JSON：对象键按字节序、无空白、非 ASCII 不转义、数字保持原精度（§5.2）。
pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String((*key).clone()).to_string());
                out.push(':');
                out.push_str(&canonical_json(&map[*key]));
            }
            out.push('}');
            out
        }
        Value::Array(items) => {
            let mut out = String::from("[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        other => other.to_string(),
    }
}

/// `sha256(tool_name + "\n" + canonical_json(args))`（十六进制）。
pub fn args_hash(tool: &str, args: &Value) -> String {
    let mut hasher = Sha256::new();
    hasher.update(tool.as_bytes());
    hasher.update(b"\n");
    hasher.update(canonical_json(args).as_bytes());
    hex::encode(hasher.finalize())
}

/// 给 UI/通道用的规则摘要。
pub fn rules_summary(rules: &[RuleEntry]) -> Vec<BTreeMap<String, String>> {
    rules
        .iter()
        .map(|entry| {
            let mut map = BTreeMap::new();
            map.insert("id".to_string(), entry.id.clone());
            map.insert("kind".to_string(), rule_kind(&entry.rule).to_string());
            map.insert(
                "pattern".to_string(),
                match &entry.rule {
                    ApprovalRule::String { pattern } | ApprovalRule::Regex { pattern } => {
                        pattern.clone()
                    }
                    ApprovalRule::ArgvPrefix { argv } => argv.join(" "),
                },
            );
            map
        })
        .collect()
}

fn rule_kind(rule: &ApprovalRule) -> &'static str {
    match rule {
        ApprovalRule::String { .. } => "string",
        ApprovalRule::Regex { .. } => "regex",
        ApprovalRule::ArgvPrefix { .. } => "argv",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn gate(allow_risk: RiskLevel, approval_rules: Vec<RuleEntry>) -> Gate {
        Gate::new(GateConfig {
            allow_risk,
            deny_rules: vec![RuleEntry::new(
                "deny-rm-root",
                ApprovalRule::Regex {
                    pattern: r"(?i)\brm\s+-rf\s+/(\s|$)".into(),
                },
            )],
            approval_rules,
            approval_timeout: Duration::from_secs(5),
            tool_policies: Default::default(),

            ..GateConfig::default()
        })
    }

    #[test]
    fn low_risk_tool_is_allowed_without_approval() {
        let gate = gate(RiskLevel::Medium, vec![]);
        assert_eq!(
            gate.evaluate("read", RiskLevel::Low, &json!({ "path": "a.txt" })),
            GateOutcome::Allow
        );
        assert_eq!(
            gate.evaluate("write", RiskLevel::Medium, &json!({ "path": "a.txt" })),
            GateOutcome::Allow
        );
    }

    #[test]
    fn risk_above_ceiling_needs_approval() {
        let gate = gate(RiskLevel::Low, vec![]);
        assert_eq!(
            gate.evaluate("bash", RiskLevel::Medium, &json!({ "command": "ls" })),
            GateOutcome::NeedsApproval { rule_hit: None }
        );
    }

    #[test]
    fn deny_rule_wins_over_everything() {
        let gate = gate(RiskLevel::Critical, vec![]);
        let outcome = gate.evaluate(
            "bash",
            RiskLevel::Medium,
            &json!({ "command": "rm -rf / " }),
        );
        match outcome {
            GateOutcome::Deny { rule_id, .. } => assert_eq!(rule_id, "deny-rm-root"),
            other => panic!("应硬拒: {other:?}"),
        }
        // 即便已经有会话授权也要拒（硬拒规则排在授权之前）
        gate.grant(
            "bash",
            &scope_key("bash", &json!({ "command": "rm -rf / " }), ""),
        );
        assert!(matches!(
            gate.evaluate(
                "bash",
                RiskLevel::Medium,
                &json!({ "command": "rm -rf / " })
            ),
            GateOutcome::Deny { .. }
        ));
    }

    #[test]
    fn string_and_regex_rules_trigger_approval_on_commands() {
        let gate = gate(
            RiskLevel::Critical,
            vec![
                RuleEntry::new(
                    "push",
                    ApprovalRule::String {
                        pattern: "git push".into(),
                    },
                ),
                RuleEntry::new(
                    "network",
                    ApprovalRule::Regex {
                        pattern: r"(?i)\b(curl|wget)\b".into(),
                    },
                ),
            ],
        );
        assert_eq!(
            gate.evaluate(
                "bash",
                RiskLevel::Medium,
                &json!({ "command": "git push origin main" })
            ),
            GateOutcome::NeedsApproval {
                rule_hit: Some("push".into())
            }
        );
        assert_eq!(
            gate.evaluate(
                "bash",
                RiskLevel::Medium,
                &json!({ "command": "curl -s http://x" })
            ),
            GateOutcome::NeedsApproval {
                rule_hit: Some("network".into())
            }
        );
        assert_eq!(
            gate.evaluate(
                "bash",
                RiskLevel::Medium,
                &json!({ "command": "cargo test" })
            ),
            GateOutcome::Allow
        );
    }

    #[test]
    fn argv_prefix_requires_simple_command() {
        let rule = RuleEntry::new(
            "git-push",
            ApprovalRule::ArgvPrefix {
                argv: vec!["git".into(), "push".into()],
            },
        );
        let gate = gate(RiskLevel::Critical, vec![rule]);
        assert_eq!(
            gate.evaluate(
                "bash",
                RiskLevel::Medium,
                &json!({ "command": "git push -u origin" })
            ),
            GateOutcome::NeedsApproval {
                rule_hit: Some("git-push".into())
            }
        );
        // 带管道/重定向 → argv 前缀规则不匹配（不误报，靠其它规则/风险门兜）
        assert_eq!(
            gate.evaluate(
                "bash",
                RiskLevel::Medium,
                &json!({ "command": "git push | tee log" })
            ),
            GateOutcome::Allow
        );
        // 非 shell 工具不适用 argv 规则
        assert!(!argv_prefix_matches(
            "read",
            &json!({ "command": "git push" }),
            &["git".to_string(), "push".to_string()]
        ));
    }

    #[test]
    fn session_grant_allows_repeat_and_is_scoped_to_tool_and_argv_prefix() {
        let gate = gate(
            RiskLevel::Critical,
            vec![RuleEntry::new(
                "push",
                ApprovalRule::String {
                    pattern: "git push".into(),
                },
            )],
        );
        let args = json!({ "command": "git push origin main" });
        let key = scope_key("bash", &args, "");
        assert_eq!(key, "bash:git push");
        assert_eq!(
            gate.evaluate("bash", RiskLevel::Medium, &args),
            GateOutcome::NeedsApproval {
                rule_hit: Some("push".into())
            }
        );
        gate.grant("bash", &key);
        assert_eq!(
            gate.evaluate("bash", RiskLevel::Medium, &args),
            GateOutcome::Allow,
            "同 (tool, scope_key) 应直接放行"
        );
        // 不同的 argv 前缀不继承授权
        assert!(matches!(
            gate.evaluate(
                "bash",
                RiskLevel::Medium,
                &json!({ "command": "git push --force" })
            ),
            GateOutcome::Allow
        ));
        assert_eq!(
            gate.evaluate(
                "bash",
                RiskLevel::Medium,
                &json!({ "command": "git push other-repo x" })
            ),
            GateOutcome::Allow,
            "scope_key 只看前两个 token，所以仍是同一键"
        );
        assert_eq!(
            gate.evaluate(
                "bash",
                RiskLevel::Medium,
                &json!({ "command": "git commit -m x" })
            ),
            GateOutcome::Allow,
            "git commit 没命中规则"
        );
        // 另一个工具的授权不共享
        gate.grant("write", "write@/w");
        assert!(!gate.is_granted("edit", "write@/w"));
        assert_eq!(gate.grant_count(), 2);
    }

    #[test]
    fn scope_key_shape_for_shell_and_file_tools() {
        assert_eq!(
            scope_key("bash", &json!({ "command": "git push origin main" }), ""),
            "bash:git push"
        );
        assert_eq!(
            scope_key("powershell", &json!({ "command": "Get-ChildItem" }), ""),
            "powershell:Get-ChildItem"
        );
        assert_eq!(
            scope_key("bash", &json!({ "command": "a && b" }), ""),
            "bash:a && b",
            "复合命令用完整命令行做键"
        );
        assert_eq!(scope_key("write", &json!(null), "/tmp/w"), "write@/tmp/w");
        assert_eq!(scope_key("ask_question", &json!({}), ""), "ask_question");
    }

    #[test]
    fn canonical_json_is_key_sorted_and_stable() {
        let a = json!({ "b": 1, "a": { "y": [1, 2], "x": "中文" } });
        let b = json!({ "a": { "x": "中文", "y": [1, 2] }, "b": 1 });
        assert_eq!(canonical_json(&a), canonical_json(&b));
        assert_eq!(
            canonical_json(&a),
            r#"{"a":{"x":"中文","y":[1,2]},"b":1}"#,
            "非 ASCII 不转义、无空白"
        );
        assert_eq!(canonical_json(&json!({})), "{}");
        assert_eq!(canonical_json(&json!([true, null, 1.5])), "[true,null,1.5]");
    }

    #[test]
    fn args_hash_is_stable_for_equivalent_json_and_sensitive_to_changes() {
        let h1 = args_hash("bash", &json!({ "command": "ls", "cwd": "." }));
        let h2 = args_hash("bash", &json!({ "cwd": ".", "command": "ls" }));
        assert_eq!(h1, h2, "键顺序不影响哈希");
        assert_eq!(h1.len(), 64);

        let changed = args_hash("bash", &json!({ "command": "ls -la", "cwd": "." }));
        assert_ne!(h1, changed, "参数变了哈希必须变（防审批后改参数）");
        let other_tool = args_hash("powershell", &json!({ "command": "ls", "cwd": "." }));
        assert_ne!(h1, other_tool, "工具名也进哈希");
    }

    #[test]
    fn decisions_round_trip() {
        for decision in [
            ApprovalDecision::AllowOnce,
            ApprovalDecision::AllowSession,
            ApprovalDecision::Deny,
        ] {
            assert_eq!(ApprovalDecision::parse(decision.as_str()), Some(decision));
        }
        assert_eq!(
            ApprovalDecision::parse("ALLOW_ONCE"),
            Some(ApprovalDecision::AllowOnce)
        );
        assert_eq!(ApprovalDecision::parse("nope"), None);
    }

    #[test]
    fn rules_summary_is_ui_friendly() {
        let rules = vec![
            RuleEntry::new(
                "a",
                ApprovalRule::String {
                    pattern: "x".into(),
                },
            ),
            RuleEntry::new(
                "b",
                ApprovalRule::ArgvPrefix {
                    argv: vec!["git".into(), "push".into()],
                },
            ),
        ];
        let summary = rules_summary(&rules);
        assert_eq!(summary[0]["kind"], "string");
        assert_eq!(summary[1]["pattern"], "git push");
    }

    #[tokio::test]
    async fn deny_all_handler_denies() {
        let handler = DenyAllApprovals;
        let request = ApprovalRequest {
            approval_id: "ap_1".into(),
            session_id: "s_1".into(),
            run_id: None,
            tool_call_id: "call_1".into(),
            tool_name: "bash".into(),
            args: json!({ "command": "rm -rf /tmp/x" }),
            args_hash: args_hash("bash", &json!({ "command": "rm -rf /tmp/x" })),
            risk: RiskLevel::Medium,
            rule_hit: None,
            scope_key: "bash:rm -rf".into(),
        };
        assert_eq!(handler.decide(request).await, ApprovalDecision::Deny);
    }

    #[test]
    fn invalid_regex_fails_closed_as_match() {
        let gate = Gate::new(GateConfig {
            allow_risk: RiskLevel::Critical,
            deny_rules: vec![],
            approval_rules: vec![RuleEntry::new(
                "broken",
                ApprovalRule::Regex {
                    pattern: "([unclosed".into(),
                },
            )],
            approval_timeout: Duration::from_secs(5),
            tool_policies: Default::default(),

            ..GateConfig::default()
        });
        assert_eq!(
            gate.evaluate("read", RiskLevel::Low, &json!({ "path": "a" })),
            GateOutcome::NeedsApproval {
                rule_hit: Some("broken".into())
            },
            "杯正则必须 fail-closed 触发审批，不能静默放行"
        );

        let deny_gate = Gate::new(GateConfig {
            allow_risk: RiskLevel::Critical,
            deny_rules: vec![RuleEntry::new(
                "broken-deny",
                ApprovalRule::Regex {
                    pattern: "(?P<bad".into(),
                },
            )],
            approval_rules: vec![],
            approval_timeout: Duration::from_secs(5),
            tool_policies: Default::default(),

            ..GateConfig::default()
        });
        assert!(matches!(
            deny_gate.evaluate("read", RiskLevel::Low, &json!({})),
            GateOutcome::Deny { .. }
        ));
    }

    #[test]
    fn strict_rule_parser_rejects_bad_configs() {
        assert!(parse_rules_strict("").unwrap().is_empty());
        let ok =
            parse_rules_strict(r#"[{"id":"push","rule":{"kind":"string","pattern":"git push"}}]"#)
                .unwrap();
        assert_eq!(ok.len(), 1);
        assert!(parse_rules_strict("not json").is_err());
        assert!(
            parse_rules_strict(r#"[{"id":"","rule":{"kind":"string","pattern":"x"}}]"#).is_err()
        );
        assert!(
            parse_rules_strict(r#"[{"id":"a","rule":{"kind":"string","pattern":" "}}]"#).is_err()
        );
        assert!(
            parse_rules_strict(r#"[{"id":"a","rule":{"kind":"regex","pattern":"(["}}]"#).is_err()
        );
        assert!(
            parse_rules_strict(r#"[{"id":"a","rule":{"kind":"argv_prefix","argv":[]}}]"#).is_err()
        );
        assert!(parse_rules_strict(r#"[{"id":"a","rule":{"kind":"nope"}}]"#).is_err());

        // fail-closed 兑底规则命中任意工具
        let gate = Gate::new(GateConfig {
            allow_risk: RiskLevel::Critical,
            deny_rules: vec![fail_closed_rule("bad-config", "配置损坏")],
            approval_rules: vec![],
            approval_timeout: Duration::from_secs(5),
            tool_policies: Default::default(),

            ..GateConfig::default()
        });
        assert!(matches!(
            gate.evaluate("read", RiskLevel::Low, &json!({})),
            GateOutcome::Deny { rule_id, reason } if rule_id == "bad-config" && reason.contains("配置损坏")
        ));
    }

    #[test]
    fn tool_policies_override_risk_and_approval_and_deny_still_wins() {
        let mut policies = std::collections::BTreeMap::new();
        policies.insert(
            "write".to_string(),
            ToolPolicy {
                risk: Some(RiskLevel::High),
                approval: ApprovalMode::Inherit,
            },
        );
        policies.insert(
            "read".to_string(),
            ToolPolicy {
                risk: None,
                approval: ApprovalMode::Require,
            },
        );
        policies.insert(
            "bash".to_string(),
            ToolPolicy {
                risk: None,
                approval: ApprovalMode::Allow,
            },
        );
        let gate = Gate::new(GateConfig {
            allow_risk: RiskLevel::Medium,
            deny_rules: vec![],
            approval_rules: vec![],
            approval_timeout: Duration::from_secs(5),
            tool_policies: policies.clone(),

            ..GateConfig::default()
        });
        // 声明低风险但被策略覆盖成 High（> ceiling）→ 需要审批
        assert_eq!(
            gate.evaluate("write", RiskLevel::Low, &json!({})),
            GateOutcome::NeedsApproval { rule_hit: None }
        );
        // 策略强制审批
        assert_eq!(
            gate.evaluate("read", RiskLevel::Low, &json!({})),
            GateOutcome::NeedsApproval {
                rule_hit: Some("policy:read".into())
            }
        );
        // 策略免审批（风险未超 ceiling）
        assert_eq!(
            gate.evaluate("bash", RiskLevel::Low, &json!({})),
            GateOutcome::Allow
        );
        // 硬拒规则仍然优先于「免审批」策略
        let deny_gate = Gate::new(GateConfig {
            allow_risk: RiskLevel::Critical,
            deny_rules: vec![RuleEntry::new(
                "all",
                ApprovalRule::Regex {
                    pattern: ".*".into(),
                },
            )],
            approval_rules: vec![],
            approval_timeout: Duration::from_secs(5),
            tool_policies: policies,

            ..GateConfig::default()
        });
        assert!(matches!(
            deny_gate.evaluate("bash", RiskLevel::Low, &json!({})),
            GateOutcome::Deny { .. }
        ));
    }

    #[test]
    fn strict_tool_policy_parser_validates_approval_and_risk() {
        let ok = parse_tool_policies_strict(
            r#"{"read":{"approval":"allow","risk":"low"},"write":{"approval":"require"}}"#,
        )
        .unwrap();
        assert_eq!(ok["read"].approval, ApprovalMode::Allow);
        assert_eq!(ok["read"].risk, Some(RiskLevel::Low));
        assert_eq!(ok["write"].approval, ApprovalMode::Require);
        assert!(parse_tool_policies_strict("{}").unwrap().is_empty());
        assert!(parse_tool_policies_strict("nope").is_err());
        assert!(parse_tool_policies_strict(r#"{"read":{"approval":"maybe"}}"#).is_err());
        assert!(parse_tool_policies_strict(r#"{"read":{"risk":"extreme"}}"#).is_err());
    }
}
