//! 自定义工具：HTTP 请求工具与脚本工具。
//!
//! 配置来自 `custom-tools.json`（JSON 数组），由 `kind` 区分：
//! ```json
//! { "kind": "http", "name": "weather", "method": "GET",
//!   "url": "https://example.com/api?q={{city}}", "headers": {}, "body": null,
//!   "description": "查天气", "risk": "low", "params": { "type": "object", "properties": {} } }
//! { "kind": "script", "name": "my-script", "runtime": "node", "file": "my-script.js",
//!   "description": "跑脚本", "risk": "medium", "params": { ... } }
//! ```
//! `{{参数名}}` 会从模型给的工具参数里替换（URL 里做百分号编码）；脚本通过环境变量
//! `WC_TOOL_ARGS` 拿到参数 JSON。风险档由配置声明（默认 `medium`），仍受运行级上限与审批门约束。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cli_tool::validate_cli_tool_name;
use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::{ToolContext, run_external_shell};
use wc_core::ErrorCode;

/// 允许的脚本运行时。
pub const SCRIPT_RUNTIMES: [&str; 8] = [
    "node",
    "python",
    "python3",
    "powershell",
    "pwsh",
    "bash",
    "sh",
    "cmd",
];

const HTTP_METHODS: [&str; 6] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"];
const DEFAULT_TIMEOUT_SECONDS: u64 = 30;

/// 一条自定义工具配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum CustomToolSpec {
    Http {
        name: String,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        method: Option<String>,
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        risk: Option<String>,
        #[serde(default)]
        params: Option<Value>,
        #[serde(default)]
        enabled: Option<bool>,
        #[serde(default)]
        timeout_seconds: Option<u64>,
    },
    Script {
        name: String,
        #[serde(default)]
        description: Option<String>,
        runtime: String,
        /// 相对脚本目录的文件名（如 `my-script.js`）。
        file: String,
        #[serde(default)]
        risk: Option<String>,
        #[serde(default)]
        params: Option<Value>,
        #[serde(default)]
        enabled: Option<bool>,
        #[serde(default)]
        timeout_seconds: Option<u64>,
    },
}

impl CustomToolSpec {
    pub fn name(&self) -> &str {
        match self {
            CustomToolSpec::Http { name, .. } | CustomToolSpec::Script { name, .. } => name,
        }
    }

    pub fn is_enabled(&self) -> bool {
        match self {
            CustomToolSpec::Http { enabled, .. } | CustomToolSpec::Script { enabled, .. } => {
                enabled.unwrap_or(true)
            }
        }
    }

    pub fn risk_level(&self) -> RiskLevel {
        let risk = match self {
            CustomToolSpec::Http { risk, .. } | CustomToolSpec::Script { risk, .. } => {
                risk.as_deref()
            }
        };
        risk.and_then(RiskLevel::parse).unwrap_or(RiskLevel::Medium)
    }

    pub fn description(&self) -> Option<&str> {
        match self {
            CustomToolSpec::Http { description, .. }
            | CustomToolSpec::Script { description, .. } => description.as_deref(),
        }
    }

    pub fn params(&self) -> Value {
        match self {
            CustomToolSpec::Http { params, .. } | CustomToolSpec::Script { params, .. } => params
                .clone()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
        }
    }

    pub fn timeout_seconds(&self) -> u64 {
        let raw = match self {
            CustomToolSpec::Http {
                timeout_seconds, ..
            }
            | CustomToolSpec::Script {
                timeout_seconds, ..
            } => *timeout_seconds,
        };
        raw.unwrap_or(DEFAULT_TIMEOUT_SECONDS).clamp(1, 120)
    }

    /// 配置校验（名称、URL/方法、脚本运行时等）。
    pub fn validate(&self) -> Result<(), String> {
        validate_cli_tool_name(self.name())?;
        match self {
            CustomToolSpec::Http {
                name,
                method,
                url,
                headers,
                params,
                risk,
                ..
            } => {
                let method = method.as_deref().unwrap_or("GET").to_ascii_uppercase();
                if !HTTP_METHODS.contains(&method.as_str()) {
                    return Err(format!(
                        "HTTP 工具 {name} 的 method 不支持：{method}（允许 GET/POST/PUT/PATCH/DELETE/HEAD）"
                    ));
                }
                let url = url.trim();
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err(format!(
                        "HTTP 工具 {name} 的 url 必须以 http:// 或 https:// 开头"
                    ));
                }
                if headers.keys().any(|key| key.trim().is_empty()) {
                    return Err(format!("HTTP 工具 {name} 的 headers 不能有空键名"));
                }
                if let Some(risk) = risk
                    && RiskLevel::parse(risk).is_none()
                {
                    return Err(format!(
                        "工具 {name} 的 risk 非法：{risk}（允许 low/medium/high/critical）"
                    ));
                }
                validate_params(name, params.as_ref())
            }
            CustomToolSpec::Script {
                name,
                runtime,
                file,
                params,
                risk,
                ..
            } => {
                if !SCRIPT_RUNTIMES.contains(&runtime.as_str()) {
                    return Err(format!(
                        "脚本工具 {name} 的 runtime 不支持：{runtime}（允许 {}）",
                        SCRIPT_RUNTIMES.join("/")
                    ));
                }
                let file = file.trim();
                if file.is_empty() {
                    return Err(format!("脚本工具 {name} 缺少 file"));
                }
                let path = Path::new(file);
                if path.is_absolute()
                    || path
                        .components()
                        .any(|part| matches!(part, std::path::Component::ParentDir))
                {
                    return Err(format!(
                        "脚本工具 {name} 的 file 必须是脚本目录内的相对路径"
                    ));
                }
                if let Some(risk) = risk
                    && RiskLevel::parse(risk).is_none()
                {
                    return Err(format!(
                        "工具 {name} 的 risk 非法：{risk}（允许 low/medium/high/critical）"
                    ));
                }
                validate_params(name, params.as_ref())
            }
        }
    }
}

fn validate_params(name: &str, params: Option<&Value>) -> Result<(), String> {
    if let Some(params) = params
        && !params.is_object()
    {
        return Err(format!(
            "工具 {name} 的 params 必须是 JSON 对象（JSON Schema）"
        ));
    }
    Ok(())
}

/// 解析 `custom-tools.json` 内容。
pub fn parse_custom_tools(text: &str) -> Result<Vec<CustomToolSpec>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let specs: Vec<CustomToolSpec> = serde_json::from_str(text)
        .map_err(|error| format!("custom-tools.json 解析失败: {error}"))?;
    let mut names = std::collections::HashSet::new();
    for spec in &specs {
        spec.validate()?;
        if !names.insert(spec.name().to_string()) {
            return Err(format!("custom-tools.json 里工具名重复：{}", spec.name()));
        }
    }
    Ok(specs)
}

/// 把配置数组包装成可注册工具（过滤 `enabled=false`；脚本路径按 `script_dir` 解析）。
pub fn tools_from_custom_specs(
    specs: Vec<CustomToolSpec>,
    script_dir: &Path,
) -> Vec<Arc<dyn Tool>> {
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    for spec in specs {
        if !spec.is_enabled() || spec.validate().is_err() {
            continue;
        }
        match &spec {
            CustomToolSpec::Http { .. } => {
                tools.push(Arc::new(HttpTool::from_spec(spec)) as Arc<dyn Tool>);
            }
            CustomToolSpec::Script { file, .. } => {
                let path = script_dir.join(file);
                tools.push(Arc::new(ScriptTool::new(spec, path)) as Arc<dyn Tool>);
            }
        }
    }
    tools
}

/// HTTP 自定义工具。
pub struct HttpTool {
    spec: CustomToolSpec,
    risk: RiskLevel,
}

impl HttpTool {
    pub fn from_spec(spec: CustomToolSpec) -> Self {
        let risk = spec.risk_level();
        Self { spec, risk }
    }
}

/// 把 `{{field}}` 占位符替换为参数值；`encode_url` 时对值做百分号编码。
fn render_template(template: &str, args: &Value, encode_url: bool) -> Result<String, String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let Some(end_rel) = rest[start + 2..].find("}}") else {
            break;
        };
        let end = start + 2 + end_rel;
        out.push_str(&rest[..start]);
        let field = rest[start + 2..end].trim();
        if field.is_empty() {
            out.push_str("{{}}");
        } else {
            let value = args.get(field).ok_or_else(|| format!("缺少参数 {field}"))?;
            let text = match value {
                Value::Null => return Err(format!("参数 {field} 不能为空")),
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            if encode_url {
                out.push_str(&encode_uri_component(&text));
            } else {
                out.push_str(&text);
            }
        }
        rest = &rest[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// 校验 params schema 里的 `required` 字段是否都给了值。
fn validate_required(args: &Value, params: &Value) -> Result<(), String> {
    let Some(required) = params.get("required").and_then(Value::as_array) else {
        return Ok(());
    };
    for field in required.iter().filter_map(Value::as_str) {
        let missing = match args.get(field) {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => text.is_empty(),
            _ => false,
        };
        if missing {
            return Err(format!("缺少必填参数 {field}"));
        }
    }
    Ok(())
}

#[async_trait]
impl Tool for HttpTool {
    fn name(&self) -> &str {
        self.spec.name()
    }

    fn spec(&self) -> ToolSpec {
        let description = match &self.spec {
            CustomToolSpec::Http {
                name,
                description,
                method,
                url,
                ..
            } => description.clone().unwrap_or_else(|| {
                format!(
                    "HTTP 工具（{} {}）",
                    method.as_deref().unwrap_or("GET").to_ascii_uppercase(),
                    url
                ) + &format!(" — {name}")
            }),
            _ => "HTTP 工具".to_string(),
        };
        ToolSpec {
            name: self.spec.name().to_string(),
            description,
            parameters: self.spec.params(),
        }
    }

    fn risk(&self) -> RiskLevel {
        self.risk
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let CustomToolSpec::Http {
            method,
            url,
            headers,
            body,
            ..
        } = &self.spec
        else {
            return ToolOutcome::failed(ErrorCode::Internal, "工具配置类型错误");
        };
        let params = self.spec.params();
        if let Err(message) = validate_required(&args, &params) {
            return ToolOutcome::failed(ErrorCode::ToolArgs, message);
        }
        let rendered_url = match render_template(url, &args, true) {
            Ok(value) => value,
            Err(message) => return ToolOutcome::failed(ErrorCode::ToolArgs, message),
        };
        let method_text = method.as_deref().unwrap_or("GET").to_ascii_uppercase();
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(self.spec.timeout_seconds()))
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                return ToolOutcome::failed(
                    ErrorCode::Internal,
                    format!("创建 HTTP 客户端失败: {error}"),
                );
            }
        };
        let mut request = match reqwest::Method::from_bytes(method_text.as_bytes()) {
            Ok(method) => client.request(method, &rendered_url),
            Err(error) => {
                return ToolOutcome::failed(
                    ErrorCode::ToolArgs,
                    format!("非法 HTTP 方法 {method_text}: {error}"),
                );
            }
        };
        let mut has_content_type = false;
        for (key, template) in headers {
            let value = match render_template(template, &args, false) {
                Ok(value) => value,
                Err(message) => return ToolOutcome::failed(ErrorCode::ToolArgs, message),
            };
            if key.eq_ignore_ascii_case("content-type") {
                has_content_type = true;
            }
            request = request.header(key, value);
        }
        if let Some(template) = body {
            let rendered = match render_template(template, &args, false) {
                Ok(value) => value,
                Err(message) => return ToolOutcome::failed(ErrorCode::ToolArgs, message),
            };
            if !has_content_type {
                request = request.header("content-type", "application/json");
            }
            request = request.body(rendered);
        }
        let cancelled = ctx.cancel.cancelled();
        tokio::pin!(cancelled);
        let response = tokio::select! {
            _ = &mut cancelled => return ToolOutcome::cancelled(),
            result = request.send() => result,
        };
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                return ToolOutcome::failed(ErrorCode::Internal, format!("HTTP 请求失败: {error}"));
            }
        };
        let status = response.status();
        let text = tokio::select! {
            _ = &mut cancelled => return ToolOutcome::cancelled(),
            result = response.text() => result,
        };
        let text = match text {
            Ok(text) => text,
            Err(error) => {
                return ToolOutcome::failed(
                    ErrorCode::Internal,
                    format!("读取 HTTP 响应失败: {error}"),
                );
            }
        };
        let body_preview: String = text.chars().take(100_000).collect();
        if status.is_success() {
            ToolOutcome::ok(format!("HTTP {}\n{}", status.as_u16(), body_preview))
        } else {
            ToolOutcome::failed(
                ErrorCode::Internal,
                format!("HTTP {}: {}", status.as_u16(), body_preview),
            )
        }
    }
}

/// 脚本自定义工具。
pub struct ScriptTool {
    spec: CustomToolSpec,
    risk: RiskLevel,
    script_path: PathBuf,
}

impl ScriptTool {
    pub fn new(spec: CustomToolSpec, script_path: PathBuf) -> Self {
        let risk = spec.risk_level();
        Self {
            spec,
            risk,
            script_path,
        }
    }
}

#[async_trait]
impl Tool for ScriptTool {
    fn name(&self) -> &str {
        self.spec.name()
    }

    fn spec(&self) -> ToolSpec {
        let description = match &self.spec {
            CustomToolSpec::Script { runtime, file, .. } => self
                .spec
                .description()
                .map(str::to_string)
                .unwrap_or_else(|| format!("脚本工具（{runtime} {file}）")),
            _ => "脚本工具".to_string(),
        };
        ToolSpec {
            name: self.spec.name().to_string(),
            description,
            parameters: self.spec.params(),
        }
    }

    fn risk(&self) -> RiskLevel {
        self.risk
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let params = self.spec.params();
        if let Err(message) = validate_required(&args, &params) {
            return ToolOutcome::failed(ErrorCode::ToolArgs, message);
        }
        if !self.script_path.is_file() {
            return ToolOutcome::failed(
                ErrorCode::Internal,
                format!("脚本文件不存在: {}", self.script_path.display()),
            );
        }
        let CustomToolSpec::Script { runtime, .. } = &self.spec else {
            return ToolOutcome::failed(ErrorCode::Internal, "工具配置类型错误");
        };
        let path_text = self.script_path.to_string_lossy().to_string();
        let mut process = match runtime.as_str() {
            "node" => {
                let mut process = tokio::process::Command::new("node");
                process.arg(&path_text);
                process
            }
            "python" | "python3" => {
                let mut process = tokio::process::Command::new(runtime);
                process.arg(&path_text);
                process
            }
            "powershell" | "pwsh" => {
                let mut process = tokio::process::Command::new(runtime);
                process
                    .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                    .arg(&path_text);
                process
            }
            "bash" | "sh" => {
                let mut process = tokio::process::Command::new(runtime);
                process.arg(&path_text);
                process
            }
            "cmd" => {
                let mut process = tokio::process::Command::new("cmd");
                process.args(["/C"]).arg(&path_text);
                process
            }
            other => {
                return ToolOutcome::failed(
                    ErrorCode::ToolArgs,
                    format!("不支持的脚本运行时 {other}"),
                );
            }
        };
        // 参数 JSON 过大接近 Windows 环境块上限（32KB）时改走临时参数文件：
        // 脚本可从 WC_TOOL_ARGS_FILE 读完整 JSON（WC_TOOL_ARGS 置为空对象占位）。
        let args_text = args.to_string();
        let mut temp_args_file: Option<std::path::PathBuf> = None;
        if args_text.len() > 16_000 {
            let args_path = std::env::temp_dir().join(format!(
                "wc-tool-args-{}.json",
                wc_core::ids::new_id("args")
            ));
            if std::fs::write(&args_path, args_text.as_bytes()).is_ok() {
                process.env(
                    "WC_TOOL_ARGS_FILE",
                    args_path.to_string_lossy().to_string(),
                );
                process.env("WC_TOOL_ARGS", "{}");
                temp_args_file = Some(args_path);
            } else {
                process.env("WC_TOOL_ARGS", &args_text);
            }
        } else {
            process.env("WC_TOOL_ARGS", &args_text);
        }
        process.env("WC_TOOL_NAME", self.spec.name());
        process.env("WC_WORKDIR", ctx.workdir.to_string_lossy().to_string());
        let timeout = self.spec.timeout_seconds();
        let outcome =
            run_external_shell(ctx, &mut process, json!({ "timeout_seconds": timeout })).await;
        // 用完清理临时参数文件（脚本进程已退出/被终止）。
        if let Some(path) = temp_args_file
            && let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %path.display(), %error, "清理自定义工具临时参数文件失败");
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_http_and_script_specs() {
        let specs = parse_custom_tools(
            r#"[
                {"kind":"http","name":"weather","method":"GET","url":"https://example.com/q={{city}}",
                 "params":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}},
                {"kind":"script","name":"my-script","runtime":"node","file":"my-script.js"}
            ]"#,
        )
        .unwrap();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].name(), "weather");
        assert_eq!(specs[1].risk_level(), RiskLevel::Medium);

        let bad = parse_custom_tools(r#"[{"kind":"http","name":"bad","url":"ftp://example.com"}]"#)
            .unwrap_err();
        assert!(bad.contains("http://"));
        let bad = parse_custom_tools(
            r#"[{"kind":"script","name":"bad","runtime":"ruby","file":"x.rb"}]"#,
        )
        .unwrap_err();
        assert!(bad.contains("runtime"));
        let duplicate = parse_custom_tools(
            r#"[
                {"kind":"http","name":"dup","url":"https://example.com/a"},
                {"kind":"http","name":"dup","url":"https://example.com/b"}
            ]"#,
        )
        .unwrap_err();
        assert!(duplicate.contains("重复"), "{duplicate}");
    }

    #[test]
    fn renders_templates_with_url_encoding() {
        let args = json!({"city": "北京/上海", "name": "wind"});
        assert_eq!(
            render_template("https://example.com/q={{city}}", &args, true).unwrap(),
            "https://example.com/q=%E5%8C%97%E4%BA%AC%2F%E4%B8%8A%E6%B5%B7"
        );
        assert_eq!(
            render_template("{\"name\":\"{{name}}\"}", &args, false).unwrap(),
            "{\"name\":\"wind\"}"
        );
        assert!(render_template("{{missing}}", &args, false).is_err());
    }

    #[test]
    fn validates_required_params() {
        let params = json!({"type":"object","required":["city"]});
        assert!(validate_required(&json!({}), &params).is_err());
        assert!(validate_required(&json!({"city": ""}), &params).is_err());
        assert!(validate_required(&json!({"city": "北京"}), &params).is_ok());
    }
}
