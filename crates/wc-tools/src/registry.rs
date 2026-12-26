//! 工具注册表与统一调用入口（含风险上限判定）。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use wc_core::ErrorCode;

use crate::risk::{DEFAULT_ALLOW_RISK, RiskLevel};
use crate::scope::ToolContext;
use crate::tools;
use crate::truncate::truncate_for_model;

/// 工具调用结果状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Ok,
    Failed,
    Denied,
    Timeout,
    Cancelled,
}

impl ToolStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Denied => "denied",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
        }
    }
}

/// 一次工具调用的结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutcome {
    pub status: ToolStatus,
    /// 进 transcript 的输出（已截断）。
    pub output: String,
    pub truncated: bool,
    pub duration_ms: u64,
    /// 失败/拒绝时的稳定错误码（便于断言与 UI 展示）。
    pub error_code: Option<ErrorCode>,
}

impl ToolOutcome {
    pub fn ok(output: impl Into<String>) -> Self {
        let raw = output.into();
        let truncated = truncate_for_model(&raw);
        Self {
            status: ToolStatus::Ok,
            output: truncated.text,
            truncated: truncated.truncated,
            duration_ms: 0,
            error_code: None,
        }
    }

    pub fn failed(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            status: ToolStatus::Failed,
            output: message.into(),
            truncated: false,
            duration_ms: 0,
            error_code: Some(code),
        }
    }

    pub fn denied(message: impl Into<String>) -> Self {
        Self {
            status: ToolStatus::Denied,
            output: message.into(),
            truncated: false,
            duration_ms: 0,
            error_code: Some(ErrorCode::ToolDenied),
        }
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self {
            status: ToolStatus::Timeout,
            output: message.into(),
            truncated: false,
            duration_ms: 0,
            error_code: Some(ErrorCode::ToolTimeout),
        }
    }

    pub fn cancelled() -> Self {
        Self {
            status: ToolStatus::Cancelled,
            output: "调用已取消".to_string(),
            truncated: false,
            duration_ms: 0,
            error_code: Some(ErrorCode::Cancelled),
        }
    }

    /// 是否算成功。
    pub fn is_ok(&self) -> bool {
        self.status == ToolStatus::Ok
    }
}

/// 一个可调用工具。
#[async_trait]
pub trait Tool: Send + Sync {
    /// 工具名（与模型看到的一致）。
    fn name(&self) -> &str;
    /// 给模型的规格。
    fn spec(&self) -> wc_llm_types::ToolSpec;
    /// 风险档。
    fn risk(&self) -> RiskLevel;
    /// 审批/执行前的参数校验（默认不校验）。返回 `Err` 时直接以参数错误失败，
    /// 不进入审批门（避免人工/模型批准后才发现参数非法）。
    fn validate_args(&self, _args: &Value) -> Result<(), String> {
        Ok(())
    }
    /// 执行。
    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome;
}

/// 让 `wc-tools` 不直接依赖 `wc-llm`：这里用一个等价结构体，注册表对外转成 `ToolSpec`。
pub mod wc_llm_types {
    pub use crate::registry::ToolSpec;
}

/// 工具规格（与 `wc-llm::ToolSpec` 字段一致；由 host 层做转换）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// 工具注册表。
#[derive(Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
    ceiling: RiskLevel,
    /// 延迟加载的工具名：仍可调用，但不进入每轮发给模型的 tool_specs。
    deferred: BTreeSet<String>,
}

impl ToolRegistry {
    /// 空注册表。
    pub fn empty(ceiling: RiskLevel) -> Self {
        Self {
            tools: BTreeMap::new(),
            ceiling,
            deferred: BTreeSet::new(),
        }
    }

    /// 默认风险上限（medium）的内置工具集。
    pub fn builtin() -> Self {
        Self::builtin_with_ceiling(DEFAULT_ALLOW_RISK)
    }

    /// 按指定风险上限构造内置工具集。
    pub fn builtin_with_ceiling(ceiling: RiskLevel) -> Self {
        let mut registry = Self::empty(ceiling);
        registry.register(Arc::new(tools::ReadTool));
        registry.register(Arc::new(tools::WriteTool));
        registry.register(Arc::new(tools::EditTool));
        registry.register(Arc::new(tools::GrepTool));
        registry.register(Arc::new(tools::FindTool));
        registry.register(Arc::new(tools::LsTool));
        registry.register(Arc::new(tools::BashTool));
        registry.register(Arc::new(tools::PowerShellTool));
        for tool in crate::sec_tools::all_tools() {
            registry.register_deferred(tool);
        }
        registry
    }

    /// 注册常驻工具（同名覆盖）。
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.name().to_string();
        self.deferred.remove(&name);
        self.tools.insert(name, tool);
    }

    /// 注册延迟加载工具（同名覆盖）：仍可经 `tool_call` 调用，但不占每轮 schema。
    pub fn register_deferred(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.name().to_string();
        self.deferred.insert(name.clone());
        self.tools.insert(name, tool);
    }

    /// 从注册表移除一个工具（`tools.disabled` 用）；不存在时忽略。
    pub fn remove(&mut self, name: &str) -> bool {
        self.deferred.remove(name);
        self.tools.remove(name).is_some()
    }

    pub fn ceiling(&self) -> RiskLevel {
        self.ceiling
    }

    /// 全部工具名（升序）。
    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    /// 工具的风险档。
    pub fn risk_of(&self, name: &str) -> Option<RiskLevel> {
        self.tools.get(name).map(|tool| tool.risk())
    }

    /// 常驻工具（非 deferred）的规格列表。
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .iter()
            .filter(|(name, _)| !self.deferred.contains(*name))
            .map(|(_, tool)| tool.spec())
            .collect()
    }

    /// 把风险档转成 `wc-llm::ToolSpec` 的适配由 `wc-server`/`wc-agent` 完成；
    /// 这里提供 `(name, description, parameters)` 的元组形式以避开 crate 间类型耦合。
    pub fn spec_tuples(&self) -> Vec<(String, String, Value)> {
        self.specs()
            .into_iter()
            .map(|spec| (spec.name, spec.description, spec.parameters))
            .collect()
    }

    /// 全部工具（含延迟加载）的规格元组，供管理面展示，不用于模型请求。
    pub fn all_spec_tuples(&self) -> Vec<(String, String, Value)> {
        self.tools
            .values()
            .map(|tool| {
                let spec = tool.spec();
                (spec.name, spec.description, spec.parameters)
            })
            .collect()
    }

    /// 延迟加载的工具名（升序）。
    pub fn deferred_names(&self) -> Vec<String> {
        self.deferred.iter().cloned().collect()
    }

    /// 是否存在延迟加载工具（决定是否装配元工具）。
    pub fn has_deferred(&self) -> bool {
        !self.deferred.is_empty()
    }

    /// 按名称取完整规格（含延迟加载工具）。
    pub fn spec_by_name(&self, name: &str) -> Option<ToolSpec> {
        self.tools.get(name).map(|tool| tool.spec())
    }

    /// 工具能力元数据（`wc-tools::catalog`）。
    pub fn meta(&self, name: &str) -> Option<&'static crate::catalog::ToolMeta> {
        crate::catalog::meta(name)
    }

    /// 按意图检索已注册工具（元数据 + 完整规格）。
    pub fn search(
        &self,
        query: &str,
        limit: usize,
    ) -> Vec<(&'static crate::catalog::ToolMeta, ToolSpec)> {
        crate::catalog::search_registry(self, query, limit)
    }

    /// 预校验工具参数（不存在/未实现校验时返回 `Ok`，由执行阶段兜底）。
    pub fn validate_args(&self, name: &str, args: &Value) -> Result<(), String> {
        match self.tools.get(name) {
            Some(tool) => tool.validate_args(args),
            None => Ok(()),
        }
    }

    /// 统一调用入口：风险判定 → 执行 → 计时。
    pub async fn call(&self, name: &str, ctx: &ToolContext, args: Value) -> ToolOutcome {
        self.call_authorized(name, ctx, args, None, false).await
    }

    /// 带生效风险档与审批结果的调用入口：
    /// - `risk_override`：逐工具策略覆盖后的生效风险档（`None` = 工具自声明风险档）；
    /// - `approved`：已经过审批门批准（人工 / approver 模型 / Turbo）的调用，不再被风险上限拒绝
    ///   （审批结果是最终结果；硬拒规则与目标范围拒绝已在审批门之前生效）。
    pub async fn call_authorized(
        &self,
        name: &str,
        ctx: &ToolContext,
        args: Value,
        risk_override: Option<RiskLevel>,
        approved: bool,
    ) -> ToolOutcome {
        let Some(tool) = self.tools.get(name) else {
            return ToolOutcome::failed(ErrorCode::ToolNotFound, format!("未知工具: {name}"));
        };
        let risk = risk_override.unwrap_or_else(|| tool.risk());
        if !approved && risk > self.ceiling {
            return ToolOutcome::denied(format!(
                "工具 {name} 的风险档 {} 超过当前上限 {}（可在设置里提升 tools.allow_risk，或经审批门批准）",
                risk.as_str(),
                self.ceiling.as_str()
            ));
        }
        if let Err(message) = tool.validate_args(&args) {
            return ToolOutcome::failed(
                ErrorCode::ToolArgs,
                format!("工具参数错误（{name}）：{message}"),
            );
        }
        if ctx.cancel.is_cancelled() {
            return ToolOutcome::cancelled();
        }

        let started = Instant::now();
        // 软纠偏：shell 里出现可被内置专用工具替代的典型命令时，在输出前附加提示（不阻止执行）。
        let shell_hint = if matches!(name, "bash" | "powershell") {
            args.get("command")
                .and_then(Value::as_str)
                .and_then(crate::catalog::shell_scan_hint)
        } else {
            None
        };
        let mut outcome = tool.call(ctx, args).await;
        outcome.duration_ms = started.elapsed().as_millis() as u64;
        if let Some(hint) = shell_hint {
            outcome.output = format!(
                "[工具选择提示] {} 建议改用内置工具 `{}`（可用 tool_search{{\"query\":\"{}\"}} 或 tool_list{{\"name\":\"{}\"}} 查看参数；直接调用或经 tool_call 调用）。\n---\n{}",
                hint.reason, hint.tool, hint.tool, hint.tool, outcome.output
            );
        }
        // 统一再做一次截断保护：任何工具都不能把无界输出塞进 transcript。
        if outcome.status == ToolStatus::Ok && !outcome.truncated {
            let truncated = truncate_for_model(&outcome.output);
            outcome.truncated = truncated.truncated;
            outcome.output = truncated.text;
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(dir: &std::path::Path) -> ToolContext {
        ToolContext::new(dir)
    }

    #[test]
    fn builtin_registry_exposes_the_nine_tools() {
        let registry = ToolRegistry::builtin();
        let names = registry.names();
        for expected in [
            "read",
            "write",
            "edit",
            "grep",
            "find",
            "ls",
            "bash",
            "powershell",
        ] {
            assert!(
                names.contains(&expected.to_string()),
                "缺少工具 {expected}: {names:?}"
            );
        }
        // ask_question 由 agent 拦截，不在注册表里
        assert!(!names.contains(&"ask_question".to_string()));
        // 8 个基础工具常驻，71 个安全工具延迟加载
        assert_eq!(registry.specs().len(), 8);
        assert_eq!(registry.deferred_names().len(), 71);
        assert!(registry.has_deferred());
        assert!(registry.spec_by_name("http_fetch").is_some());
        assert!(
            registry
                .spec_tuples()
                .iter()
                .all(|(name, _, _)| !registry.deferred_names().contains(name))
        );
    }

    #[test]
    fn risk_levels_match_the_plan() {
        let registry = ToolRegistry::builtin();
        for low in ["read", "grep", "find", "ls"] {
            assert_eq!(registry.risk_of(low), Some(RiskLevel::Low), "{low}");
        }
        for medium in ["write", "edit", "bash", "powershell"] {
            assert_eq!(
                registry.risk_of(medium),
                Some(RiskLevel::Medium),
                "{medium}"
            );
        }
        assert_eq!(registry.risk_of("nope"), None);
    }

    #[tokio::test]
    async fn unknown_tool_is_a_failure_not_a_panic() {
        let registry = ToolRegistry::builtin();
        let dir = tempfile::tempdir().unwrap();
        let outcome = registry
            .call("nope", &ctx(dir.path()), serde_json::json!({}))
            .await;
        assert_eq!(outcome.status, ToolStatus::Failed);
        assert_eq!(outcome.error_code, Some(ErrorCode::ToolNotFound));
    }

    #[tokio::test]
    async fn tool_above_ceiling_is_denied() {
        let registry = ToolRegistry::builtin_with_ceiling(RiskLevel::Low);
        let dir = tempfile::tempdir().unwrap();
        let outcome = registry
            .call(
                "write",
                &ctx(dir.path()),
                serde_json::json!({"path":"a.txt","content":"x"}),
            )
            .await;
        assert_eq!(outcome.status, ToolStatus::Denied);
        assert_eq!(outcome.error_code, Some(ErrorCode::ToolDenied));
        assert!(
            outcome.output.contains("超过当前上限"),
            "{}",
            outcome.output
        );
        assert!(
            !dir.path().join("a.txt").exists(),
            "被拒绝的调用不得有副作用"
        );
    }

    #[tokio::test]
    async fn cancelled_context_short_circuits_tools() {
        let registry = ToolRegistry::builtin();
        let dir = tempfile::tempdir().unwrap();
        let context = ctx(dir.path());
        context.cancel.cancel();
        let outcome = registry.call("ls", &context, serde_json::json!({})).await;
        assert_eq!(outcome.status, ToolStatus::Cancelled);
    }

    #[tokio::test]
    async fn outcome_records_duration() {
        let registry = ToolRegistry::builtin();
        let dir = tempfile::tempdir().unwrap();
        let outcome = registry
            .call("ls", &ctx(dir.path()), serde_json::json!({}))
            .await;
        assert!(outcome.is_ok());
        let _ = outcome.duration_ms;
    }

    #[tokio::test]
    async fn approved_call_bypasses_ceiling_and_risk_override_applies() {
        let registry = ToolRegistry::builtin_with_ceiling(RiskLevel::Low);
        let dir = tempfile::tempdir().unwrap();
        let context = ctx(dir.path());
        // 未审批且风险超上限：拒绝
        let denied = registry
            .call("write", &context, serde_json::json!({"path":"a.txt","content":"hello"}))
            .await;
        assert_eq!(denied.status, ToolStatus::Denied);
        // 审批通过后：审批结果是最终结果，不再被 ceiling 拒绝
        let approved = registry
            .call_authorized(
                "write",
                &context,
                serde_json::json!({"path":"a.txt","content":"hello"}),
                None,
                true,
            )
            .await;
        assert!(approved.is_ok(), "{}", approved.output);
        assert_eq!(std::fs::read_to_string(dir.path().join("a.txt")).unwrap(), "hello");
        // 逐工具策略把风险档覆盖为 low：未走审批也不应被原 medium 风险档拒绝
        let lowered = registry
            .call_authorized(
                "write",
                &context,
                serde_json::json!({"path":"b.txt","content":"low"}),
                Some(RiskLevel::Low),
                false,
            )
            .await;
        assert!(lowered.is_ok(), "{}", lowered.output);
        // 参数预校验在注册表统一入口同样生效（已审批也不执行非法参数）
        let invalid = registry
            .call_authorized(
                "scope_add",
                &context,
                serde_json::json!({"target": "192.168.1.16/32"}),
                None,
                true,
            )
            .await;
        assert_eq!(invalid.status, ToolStatus::Failed);
        assert_eq!(invalid.error_code, Some(ErrorCode::ToolArgs));
    }
}
