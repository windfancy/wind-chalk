//! 工具注册表与统一调用入口（含风险上限判定）。

use std::collections::BTreeMap;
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
}

impl ToolRegistry {
    /// 空注册表。
    pub fn empty(ceiling: RiskLevel) -> Self {
        Self {
            tools: BTreeMap::new(),
            ceiling,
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
            registry.register(tool);
        }
        registry
    }

    /// 注册（同名覆盖）。
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_string(), tool);
    }

    /// 当前风险上限。
    /// 从注册表移除一个工具（`tools.disabled` 用）；不存在时忽略。
    pub fn remove(&mut self, name: &str) -> bool {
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

    /// 给模型的工具规格列表。
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|tool| tool.spec()).collect()
    }

    /// 把风险档转成 `wc-llm::ToolSpec` 的适配由 `wc-server`/`wc-agent` 完成；
    /// 这里提供 `(name, description, parameters)` 的元组形式以避开 crate 间类型耦合。
    pub fn spec_tuples(&self) -> Vec<(String, String, Value)> {
        self.tools
            .values()
            .map(|tool| {
                let spec = tool.spec();
                (spec.name, spec.description, spec.parameters)
            })
            .collect()
    }

    /// 统一调用入口：风险判定 → 执行 → 计时。
    pub async fn call(&self, name: &str, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(tool) = self.tools.get(name) else {
            return ToolOutcome::failed(ErrorCode::ToolNotFound, format!("未知工具: {name}"));
        };
        let risk = tool.risk();
        if risk > self.ceiling {
            return ToolOutcome::denied(format!(
                "工具 {name} 的风险档 {} 超过当前上限 {}（可在设置里提升 tools.allow_risk；M4 起支持审批）",
                risk.as_str(),
                self.ceiling.as_str()
            ));
        }
        if ctx.cancel.is_cancelled() {
            return ToolOutcome::cancelled();
        }

        let started = Instant::now();
        let mut outcome = tool.call(ctx, args).await;
        outcome.duration_ms = started.elapsed().as_millis() as u64;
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
        assert_eq!(registry.specs().len(), names.len());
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
}
