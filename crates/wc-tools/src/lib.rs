//! `wc-tools`：内置工具、风险档、作用域、截断与子进程回收。
//!
//! M1 范围（§10）：9 个内置工具（`read` / `write` / `edit` / `grep` / `find` / `ls` /
//! `bash` / `powershell` / `ask_question`）、风险档、作用域（`workdir` + `allow_dirs`）、
//! 输出截断（2000 行 / 50 KiB，沿用 wind-pi 规则）、子进程树回收。
//! `ask_question` 需要人工回答通道，由 `wc-agent` 拦截处理，这里只提供名字与规格。
//! CLI-tool / MCP / 审批规则 / 不可信输出包裹在 M4 之前补齐。

pub mod catalog;
pub mod cli_tool;
pub mod custom_tool;
pub mod env;
pub mod gate;
pub mod mcp;
pub mod net;
pub mod output;
pub mod rate;
pub mod registry;
pub mod risk;
pub mod scope;
pub mod sec_tools;
pub mod target;
pub mod tools;
pub mod truncate;

pub use catalog::{ShellHint, ToolMeta};
pub use cli_tool::{
    CliTool, CliToolSpec, parse_cli_tools, tools_from_specs, validate_cli_tool_name,
};
pub use custom_tool::{
    CustomToolSpec, HttpTool, SCRIPT_RUNTIMES, ScriptTool, parse_custom_tools,
    tools_from_custom_specs,
};
pub use env::{FakeToolEnv, NetConfig, ToolEnv};
pub use gate::{
    ApprovalDecision, ApprovalHandler, ApprovalMode, ApprovalRequest, ApprovalResolution,
    ApprovalRule, DenyAllApprovals, Gate, GateConfig, GateOutcome, RuleEntry, ToolPolicy,
    args_hash,
    canonical_json, fail_closed_rule, parse_rules_strict, parse_tool_policies_strict, scope_key,
    validate_rule_entry,
};
pub use mcp::{
    McpClient, McpServerConfig, McpTool, McpToolInfo, connect_server_tools, parse_mcp_config,
    tool_name_for,
};
pub use output::{BOUNDARY_NOTICE, WrappedOutput, wrap_untrusted};
pub use rate::{RateLimiter, TokenBucket};
pub use registry::{Tool, ToolOutcome, ToolRegistry, ToolStatus};
pub use risk::{DEFAULT_ALLOW_RISK, RiskLevel};
pub use scope::{ScopeError, ToolContext, resolve_in_scope};
pub use target::{SharedTargetScope, TargetScope, TargetScopeMode, extract_targets};
pub use tools::run_external_shell;
pub use truncate::{DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, Truncated, truncate_for_model};

/// `ask_question` 的工具名（由 agent 层拦截，不进 `ToolRegistry`）。
pub const ASK_QUESTION_TOOL: &str = "ask_question";
