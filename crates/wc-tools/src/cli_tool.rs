//! CLI-tool（§5.1）：把本机命令行程序注册为工具。
//!
//! 配置来自 `cli-tools.json`（JSON 数组），每条：
//! ```json
//! { "name": "git-status", "command": "git", "args": ["status", "--short"],
//!   "description": "查看工作区状态", "risk": "low", "params": { "type": "object", "properties": {} } }
//! ```
//! `args` 里写 `{{参数名}}` 会从模型给的工具参数里取值（缺失时用 `?` 报参数错误）。
//! 风险档由配置声明（默认 `medium`），仍然要过运行级风险上限与审批门。

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::{ToolContext, run_external_shell};
use wc_core::ErrorCode;

/// 内置工具名（CLI-tool 不能与之重名）。
pub const BUILTIN_TOOL_NAMES: [&str; 9] = [
    "read",
    "write",
    "edit",
    "grep",
    "find",
    "ls",
    "bash",
    "powershell",
    "ask_question",
];

/// 一条 CLI-tool 配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliToolSpec {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// `low` / `medium` / `high` / `critical`（缺省 `medium`）。
    #[serde(default)]
    pub risk: Option<String>,
    /// 给模型的参数 JSON schema（缺省 `{"type":"object","properties":{}}`）。
    #[serde(default)]
    pub params: Option<Value>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

impl CliToolSpec {
    pub fn risk_level(&self) -> RiskLevel {
        self.risk
            .as_deref()
            .and_then(RiskLevel::parse)
            .unwrap_or(RiskLevel::Medium)
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

/// 工具名规则：`[A-Za-z0-9][A-Za-z0-9_.-]{0,47}`，不能与内置工具重名。
pub fn validate_cli_tool_name(name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 48 {
        return Err("工具名需 1–48 个字符".to_string());
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap_or(' ');
    if !first.is_ascii_alphanumeric() {
        return Err("工具名必须以字母或数字开头".to_string());
    }
    if !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')) {
        return Err("工具名只允许字母、数字与 _ - .".to_string());
    }
    if BUILTIN_TOOL_NAMES.contains(&name) {
        return Err(format!("工具名 {name} 与内置工具重名"));
    }
    if name.starts_with("mcp__") {
        return Err("mcp__ 前缀保留给 MCP 工具".to_string());
    }
    Ok(())
}

/// 解析 `cli-tools.json` 内容。坏条目跳过并在错误里说明（整体失败更安全：返回 Err）。
pub fn parse_cli_tools(text: &str) -> Result<Vec<CliToolSpec>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let specs: Vec<CliToolSpec> =
        serde_json::from_str(text).map_err(|error| format!("cli-tools.json 解析失败: {error}"))?;
    for spec in &specs {
        validate_cli_tool_name(&spec.name)?;
        if spec.command.trim().is_empty() {
            return Err(format!("CLI-tool {} 缺少 command", spec.name));
        }
    }
    Ok(specs)
}

/// 一个注册进 `ToolRegistry` 的 CLI 工具。
pub struct CliTool {
    spec: CliToolSpec,
    risk: RiskLevel,
}

impl CliTool {
    pub fn from_spec(spec: CliToolSpec) -> Self {
        let risk = spec.risk_level();
        Self { spec, risk }
    }

    /// 把 `args` 模板与模型参数拼成完整 argv。
    pub fn build_argv(&self, args: &Value) -> Result<Vec<String>, String> {
        let mut argv = Vec::with_capacity(self.spec.args.len());
        for token in &self.spec.args {
            if let Some(field) = placeholder_field(token) {
                let value = args.get(field).ok_or_else(|| format!("缺少参数 {field}"))?;
                let text = match value {
                    Value::String(text) => text.clone(),
                    Value::Null => return Err(format!("参数 {field} 不能为空")),
                    other => other.to_string(),
                };
                argv.push(text);
            } else {
                argv.push(token.clone());
            }
        }
        // 可选 flag：schema 里带 `x-flag` 的参数未出现在 args 模板中时按值条件追加。
        if let Some(properties) = self
            .spec
            .params
            .as_ref()
            .and_then(|params| params.get("properties"))
            .and_then(Value::as_object)
        {
            for (key, schema) in properties {
                let Some(flag) = schema.get("x-flag").and_then(Value::as_str) else {
                    continue;
                };
                // 模板里已显式写了这个 flag 或占位符时交给模板处理，避免重复。
                let template_covers = self.spec.args.iter().any(|token| {
                    token == flag || placeholder_field(token) == Some(key.as_str())
                });
                if template_covers {
                    continue;
                }
                let Some(value) = args.get(key) else {
                    continue;
                };
                let is_bool = schema.get("type").and_then(Value::as_str) == Some("boolean");
                if is_bool {
                    if value.as_bool() == Some(true) {
                        argv.push(flag.to_string());
                    }
                    continue;
                }
                match value {
                    Value::Null => {}
                    Value::String(text) if text.is_empty() => {}
                    Value::Bool(false) => {}
                    other => {
                        argv.push(flag.to_string());
                        argv.push(match other {
                            Value::String(text) => text.clone(),
                            other => other.to_string(),
                        });
                    }
                }
            }
        }
        Ok(argv)
    }
}

/// `{{field}}` → `Some("field")`。
fn placeholder_field(token: &str) -> Option<&str> {
    let inner = token.strip_prefix("{{")?.strip_suffix("}}")?;
    let trimmed = inner.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

#[async_trait]
impl Tool for CliTool {
    fn name(&self) -> &str {
        &self.spec.name
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.spec.name.clone(),
            description: self
                .spec
                .description
                .clone()
                .unwrap_or_else(|| format!("外部命令工具（{}）", self.spec.command)),
            parameters: self
                .spec
                .params
                .clone()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
        }
    }

    fn risk(&self) -> RiskLevel {
        self.risk
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let argv = match self.build_argv(&args) {
            Ok(argv) => argv,
            Err(message) => return ToolOutcome::failed(ErrorCode::ToolArgs, message),
        };
        let mut process = tokio::process::Command::new(&self.spec.command);
        process.args(&argv);
        // 复用 shell 工具的子进程回收/超时/截断实现（不经过 shell）。
        run_external_shell(ctx, &mut process, json!({})).await
    }
}

/// 把配置数组包装成可注册工具（过滤掉 `enabled=false`）。
pub fn tools_from_specs(specs: Vec<CliToolSpec>) -> Vec<Arc<dyn Tool>> {
    specs
        .into_iter()
        .filter(CliToolSpec::is_enabled)
        .map(|spec| Arc::new(CliTool::from_spec(spec)) as Arc<dyn Tool>)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn names_are_validated_against_builtins_and_pattern() {
        assert!(validate_cli_tool_name("git-status").is_ok());
        assert!(validate_cli_tool_name("my_tool.v2").is_ok());
        assert!(validate_cli_tool_name("").is_err());
        assert!(validate_cli_tool_name("-bad").is_err());
        assert!(validate_cli_tool_name("has space").is_err());
        assert!(
            validate_cli_tool_name("read").is_err(),
            "不能与内置工具重名"
        );
        assert!(validate_cli_tool_name("mcp__x__y").is_err());
    }

    #[test]
    fn specs_parse_and_reject_bad_entries() {
        let specs = parse_cli_tools(
            r#"[{"name":"git-status","command":"git","args":["status","--short"],"risk":"low"}]"#,
        )
        .unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].risk_level(), RiskLevel::Low);
        assert!(specs[0].is_enabled());
        assert!(parse_cli_tools("").unwrap().is_empty());
        assert!(parse_cli_tools("[{\"name\":\"read\",\"command\":\"x\"}]").is_err());
        assert!(parse_cli_tools("[{\"name\":\"ok\",\"command\":\"\"}]").is_err());
        assert!(parse_cli_tools("not json").is_err());
    }

    #[test]
    fn argv_substitutes_placeholders_and_reports_missing() {
        let tool = CliTool::from_spec(CliToolSpec {
            name: "greet".into(),
            command: "echo".into(),
            args: vec!["hello".into(), "{{who}}".into(), "--shout".into()],
            description: None,
            risk: Some("low".into()),
            params: None,
            enabled: None,
        });
        let argv = tool.build_argv(&json!({ "who": "world" })).unwrap();
        assert_eq!(argv, vec!["hello", "world", "--shout"]);
        let err = tool.build_argv(&json!({})).unwrap_err();
        assert!(err.contains("who"), "{err}");
        // 非字符串参数按 JSON 文本带入
        let argv = tool.build_argv(&json!({ "who": 42 })).unwrap();
        assert_eq!(argv[1], "42");
    }

    #[tokio::test]
    async fn cli_tool_runs_command_and_returns_output() {
        let tool = CliTool::from_spec(CliToolSpec {
            name: "cargo-version".into(),
            command: "cargo".into(),
            args: vec!["--version".into()],
            description: Some("打印 cargo 版本".into()),
            risk: Some("low".into()),
            params: None,
            enabled: Some(true),
        });
        assert_eq!(tool.name(), "cargo-version");
        assert_eq!(tool.risk(), RiskLevel::Low);
        assert_eq!(tool.spec().description, "打印 cargo 版本");
        let ctx = ToolContext::new(std::env::current_dir().unwrap())
            .with_timeout(Duration::from_secs(30));
        let outcome = tool.call(&ctx, json!({})).await;
        assert_eq!(outcome.status, crate::ToolStatus::Ok, "{}", outcome.output);
        assert!(outcome.output.contains("cargo"), "{}", outcome.output);
        assert!(
            outcome.output.contains("[exit code: 0]"),
            "{}",
            outcome.output
        );
    }

    #[tokio::test]
    async fn missing_binary_is_a_clear_failure() {
        let tool = CliTool::from_spec(CliToolSpec {
            name: "nope".into(),
            command: "definitely-not-a-real-binary-wc".into(),
            args: vec![],
            description: None,
            risk: None,
            params: None,
            enabled: None,
        });
        let ctx = ToolContext::new(std::env::current_dir().unwrap());
        let outcome = tool.call(&ctx, json!({})).await;
        assert_eq!(outcome.status, crate::ToolStatus::Failed);
        assert!(
            outcome.output.contains("启动子进程失败"),
            "{}",
            outcome.output
        );
    }
}
