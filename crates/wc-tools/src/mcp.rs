//! MCP 客户端（stdlib / 远程 HTTP + SSE）：把 `mcp.json` 里的 server 连上，把其工具注册为 `mcp__<server>__<tool>`。
//!
//! 支持三种 transport：
//! - `stdio`（默认，配置了 `command`）：JSON-RPC 2.0 换行分隔；
//! - `http`（Streamable HTTP，配置 `url` 即默认）：POST JSON-RPC，响应为 JSON 或 SSE；自动携带 `Mcp-Session-Id`；
//! - `sse`（旧版 HTTP+SSE）：GET 建立 SSE 流拿到 `endpoint`，再 POST JSON-RPC 到该地址。
//!
//! 流程：`initialize` → 通知 `notifications/initialized` → `tools/list`；执行工具用 `tools/call`。
//!
//! 约定：MCP 工具由外部 server 提供，风险档由配置声明（默认 `medium`），依然要过运行级风险上限与审批门；
//! 失败的 server 只记 warning，不影响运行启动。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc};

use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::{ToolContext, ToolStatus};
use wc_core::ErrorCode;

/// 默认连接超时（握手 + tools/list）。
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 协议版本（客户端声明）。
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// MCP transport 类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransportKind {
    Stdio,
    Http,
    Sse,
}

impl McpTransportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
            Self::Sse => "sse",
        }
    }
}

/// `mcp.json` 里的一条 server 配置（stdio：`command`；远程：`url` + `transport: http|sse`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// 远程 MCP 地址（http:// 或 https://）。
    #[serde(default)]
    pub url: Option<String>,
    /// `stdio` / `http`（Streamable HTTP）/ `sse`（旧版 HTTP+SSE）；缺省时按 command/url 推断。
    #[serde(default)]
    pub transport: Option<String>,
    /// 远程 MCP 的自定义请求头（如 Authorization）。
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// `low` / `medium` / `high` / `critical`（缺省 `medium`）。
    #[serde(default)]
    pub risk: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

impl McpServerConfig {
    pub fn risk_level(&self) -> RiskLevel {
        self.risk
            .as_deref()
            .and_then(RiskLevel::parse)
            .unwrap_or(RiskLevel::Medium)
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// 解析并校验 transport 类型。
    pub fn transport_kind(&self) -> Result<McpTransportKind, String> {
        let has_command = !self.command.trim().is_empty();
        let has_url = self
            .url
            .as_deref()
            .map(str::trim)
            .is_some_and(|url| !url.is_empty());
        let kind = match self
            .transport
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(|text| text.to_ascii_lowercase())
            .as_deref()
        {
            Some("stdio") => McpTransportKind::Stdio,
            Some("http") | Some("streamable_http") | Some("streamable-http") => {
                McpTransportKind::Http
            }
            Some("sse") => McpTransportKind::Sse,
            Some(other) => {
                return Err(format!(
                    "MCP server {} 的 transport 不支持：{other}（允许 stdio / http / sse）",
                    self.name
                ));
            }
            None => match (has_command, has_url) {
                (true, false) => McpTransportKind::Stdio,
                (false, true) => McpTransportKind::Http,
                (true, true) => {
                    return Err(format!(
                        "MCP server {} 同时配置了 command 与 url，请显式设置 transport（stdio / http / sse）",
                        self.name
                    ));
                }
                (false, false) => {
                    return Err(format!(
                        "MCP server {} 缺少 command（stdio）或 url（http/sse）",
                        self.name
                    ));
                }
            },
        };
        match kind {
            McpTransportKind::Stdio => {
                if !has_command {
                    return Err(format!(
                        "MCP server {} 的 stdio transport 需要 command",
                        self.name
                    ));
                }
            }
            McpTransportKind::Http | McpTransportKind::Sse => {
                let url = self.url.as_deref().unwrap_or("").trim();
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err(format!(
                        "MCP server {} 的远程 transport 需要 http:// 或 https:// 的 url",
                        self.name
                    ));
                }
            }
        }
        Ok(kind)
    }
}

/// server 名规则：`[A-Za-z0-9][A-Za-z0-9_-]{0,31}`（会进工具名前缀）。
pub fn validate_mcp_server_name(name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 32 {
        return Err("MCP server 名需 1–32 个字符".to_string());
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap_or(' ');
    if !first.is_ascii_alphanumeric() {
        return Err("MCP server 名必须以字母或数字开头".to_string());
    }
    if name.contains("__") {
        return Err("MCP server 名不能包含连续下划线 `__`（会与工具名前缀歧义）".to_string());
    }
    if !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')) {
        return Err("MCP server 名只允许字母、数字与 _ -".to_string());
    }
    Ok(())
}

/// 解析 `mcp.json`：接受 `{"servers":[...]}` 或直接数组。
pub fn parse_mcp_config(text: &str) -> Result<Vec<McpServerConfig>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value: Value =
        serde_json::from_str(text).map_err(|error| format!("mcp.json 解析失败: {error}"))?;
    let list = value
        .get("servers")
        .and_then(|servers| servers.as_array())
        .or_else(|| value.as_array())
        .cloned()
        .unwrap_or_else(|| {
            if value.is_object() && value.get("servers").is_some() {
                Vec::new()
            } else {
                vec![value.clone()]
            }
        });
    let mut configs = Vec::new();
    for item in list {
        let config: McpServerConfig = serde_json::from_value(item)
            .map_err(|error| format!("mcp.json 条目解析失败: {error}"))?;
        validate_mcp_server_name(&config.name)?;
        config.transport_kind()?;
        configs.push(config);
    }
    Ok(configs)
}

/// 工具全名：`mcp__<server>__<tool>`。
pub fn tool_name_for(server: &str, tool: &str) -> String {
    format!("mcp__{server}__{tool}")
}

/// `tools/list` 里的一条工具。
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

struct Transport {
    child: Option<Child>,
    /// Windows Job Object：Drop 时随句柄关闭一并杀掉整棵子进程树。
    #[cfg(windows)]
    job: Option<crate::tools::job_object::JobGuard>,
    writer: Option<Box<dyn AsyncWrite + Unpin + Send>>,
    reader: Option<BufReader<Box<dyn AsyncRead + Unpin + Send>>>,
    next_id: u64,
    remote: Option<RemoteTransport>,
}

impl Drop for Transport {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
        if let Some(child) = &mut self.child {
            let _ = child.start_kill();
        }
    }
}

/// 远程 MCP transport（Streamable HTTP / 旧版 HTTP+SSE）。
enum RemoteTransport {
    Http(HttpTransport),
    Sse(SseTransport),
}

impl RemoteTransport {
    async fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value, String> {
        match self {
            Self::Http(transport) => transport.request(id, method, params).await,
            Self::Sse(transport) => transport.request(id, method, params).await,
        }
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        match self {
            Self::Http(transport) => transport.notify(method, params).await,
            Self::Sse(transport) => transport.notify(method, params).await,
        }
    }
}

fn apply_headers(
    mut builder: reqwest::RequestBuilder,
    headers: &BTreeMap<String, String>,
) -> Result<reqwest::RequestBuilder, String> {
    for (key, value) in headers {
        let name = reqwest::header::HeaderName::from_bytes(key.as_bytes())
            .map_err(|error| format!("MCP 请求头名非法 {key}: {error}"))?;
        let value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|error| format!("MCP 请求头值非法 {key}: {error}"))?;
        builder = builder.header(name, value);
    }
    Ok(builder)
}

fn rpc_response_result(value: &Value, id: u64, method: &str) -> Option<Result<Value, String>> {
    let id_matches = value.get("id").and_then(|id| id.as_u64()) == Some(id)
        || value
            .get("id")
            .and_then(|id| id.as_str())
            .is_some_and(|text| text == id.to_string());
    if !id_matches {
        return None;
    }
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(|message| message.as_str())
            .unwrap_or("未知错误");
        return Some(Err(format!("MCP 错误（{method}）: {message}")));
    }
    Some(Ok(value.get("result").cloned().unwrap_or(Value::Null)))
}

/// 解析一段完整 SSE 文本里的所有 data 事件（data 行可用多行）。
fn parse_sse_data_events(text: &str) -> Vec<String> {
    let mut events: Vec<String> = Vec::new();
    let mut data = String::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if !data.trim().is_empty() {
                events.push(std::mem::take(&mut data));
            }
            data.clear();
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value);
        }
    }
    if !data.trim().is_empty() {
        events.push(data);
    }
    events
}

struct HttpTransport {
    client: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    session_id: Option<String>,
}

impl HttpTransport {
    fn new(url: &str, headers: BTreeMap<String, String>) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .build()
            .map_err(|error| format!("创建 MCP HTTP 客户端失败: {error}"))?;
        Ok(Self {
            client,
            url: url.to_string(),
            headers,
            session_id: None,
        })
    }

    async fn post(&mut self, payload: Value) -> Result<reqwest::Response, String> {
        let mut builder = self
            .client
            .post(&self.url)
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("mcp-protocol-version", MCP_PROTOCOL_VERSION)
            .json(&payload);
        if let Some(session_id) = self.session_id.as_deref() {
            builder = builder.header("mcp-session-id", session_id);
        }
        builder = apply_headers(builder, &self.headers)?;
        let response = builder
            .send()
            .await
            .map_err(|error| format!("MCP HTTP 请求失败（{}）: {error}", self.url))?;
        if let Some(session_id) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            self.session_id = Some(session_id.to_string());
        }
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            let preview: String = body.chars().take(400).collect();
            return Err(format!("MCP HTTP {}: {preview}", status.as_u16()));
        }
        Ok(response)
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value, String> {
        let response = self
            .post(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?;
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let text = response
            .text()
            .await
            .map_err(|error| format!("读取 MCP HTTP 响应失败: {error}"))?;
        if content_type.contains("text/event-stream") {
            for data in parse_sse_data_events(&text) {
                if let Ok(value) = serde_json::from_str::<Value>(&data)
                    && let Some(result) = rpc_response_result(&value, id, method)
                {
                    return result;
                }
            }
            return Err(format!("MCP HTTP SSE 响应未包含 {method} 的结果"));
        }
        let value: Value = serde_json::from_str(&text).map_err(|error| {
            format!(
                "解析 MCP HTTP 响应失败: {error}（响应: {}）",
                text.chars().take(200).collect::<String>()
            )
        })?;
        rpc_response_result(&value, id, method)
            .unwrap_or_else(|| Err(format!("MCP HTTP 响应 id 不匹配（{method}）")))
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        let _ = self
            .post(json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await?;
        Ok(())
    }
}

struct SseTransport {
    client: reqwest::Client,
    headers: BTreeMap<String, String>,
    post_url: String,
    messages: mpsc::Receiver<Value>,
    reader_task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for SseTransport {
    fn drop(&mut self) {
        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
    }
}

impl SseTransport {
    async fn connect(
        url: &str,
        headers: BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .build()
            .map_err(|error| format!("创建 MCP SSE 客户端失败: {error}"))?;
        let mut builder = client
            .get(url)
            .header(reqwest::header::ACCEPT, "text/event-stream");
        builder = apply_headers(builder, &headers)?;
        let response = tokio::time::timeout(timeout, builder.send())
            .await
            .map_err(|_| format!("连接 MCP SSE 超时（{}s）", timeout.as_secs()))?
            .map_err(|error| format!("连接 MCP SSE 失败（{url}）: {error}"))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(format!(
                "MCP SSE HTTP {}: {}",
                status.as_u16(),
                body.chars().take(400).collect::<String>()
            ));
        }
        let base_url = response.url().clone();
        let (endpoint_tx, endpoint_rx) = tokio::sync::oneshot::channel::<String>();
        let (msg_tx, msg_rx) = mpsc::channel::<Value>(128);
        let task = tokio::spawn(async move {
            let mut endpoint_tx = Some(endpoint_tx);
            let mut stream = response.bytes_stream();
            let mut buffer = String::new();
            let mut event_name = String::new();
            let mut data = String::new();
            while let Some(chunk) = stream.next().await {
                let Ok(bytes) = chunk else { break };
                buffer.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(position) = buffer.find('\n') {
                    let line = buffer[..position].trim_end_matches('\r').to_string();
                    buffer.drain(..position + 1);
                    if line.is_empty() {
                        if event_name == "endpoint" {
                            let endpoint = data.trim().to_string();
                            if let Some(tx) = endpoint_tx.take()
                                && !endpoint.is_empty()
                            {
                                let _ = tx.send(endpoint);
                            }
                        } else if !data.trim().is_empty()
                            && let Ok(value) = serde_json::from_str::<Value>(data.trim())
                        {
                            let _ = msg_tx.send(value).await;
                        }
                        event_name.clear();
                        data.clear();
                        continue;
                    }
                    if let Some(rest) = line.strip_prefix("event:") {
                        event_name = rest.trim().to_string();
                    } else if let Some(rest) = line.strip_prefix("data:") {
                        let value = rest.strip_prefix(' ').unwrap_or(rest);
                        if !data.is_empty() {
                            data.push('\n');
                        }
                        data.push_str(value);
                    }
                }
            }
        });
        let endpoint = tokio::time::timeout(timeout, endpoint_rx)
            .await
            .map_err(|_| format!("等待 MCP SSE endpoint 事件超时（{}s）", timeout.as_secs()))?
            .map_err(|_| "MCP SSE 连接在收到 endpoint 前关闭".to_string())?;
        let post_url = match reqwest::Url::parse(&endpoint) {
            Ok(url) => url,
            Err(_) => base_url
                .join(&endpoint)
                .map_err(|error| format!("解析 MCP SSE endpoint 失败（{endpoint}）: {error}"))?,
        }
        .to_string();
        Ok(Self {
            client,
            headers,
            post_url,
            messages: msg_rx,
            reader_task: Some(task),
        })
    }

    async fn post(&self, payload: Value) -> Result<reqwest::Response, String> {
        let mut builder = self
            .client
            .post(&self.post_url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&payload);
        builder = apply_headers(builder, &self.headers)?;
        let response = builder
            .send()
            .await
            .map_err(|error| format!("MCP SSE POST 失败（{}）: {error}", self.post_url))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(format!(
                "MCP SSE POST HTTP {}: {}",
                status.as_u16(),
                body.chars().take(400).collect::<String>()
            ));
        }
        Ok(response)
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value, String> {
        let response = self
            .post(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?;
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let text = response
            .text()
            .await
            .map_err(|error| format!("读取 MCP SSE POST 响应失败: {error}"))?;
        if content_type.contains("application/json")
            && !text.trim().is_empty()
            && let Ok(value) = serde_json::from_str::<Value>(&text)
            && let Some(result) = rpc_response_result(&value, id, method)
        {
            return result;
        }
        loop {
            let message = tokio::time::timeout(Duration::from_secs(120), self.messages.recv())
                .await
                .map_err(|_| format!("等待 MCP SSE 响应超时（{method}）"))?;
            let Some(value) = message else {
                return Err("MCP SSE 连接已关闭".to_string());
            };
            if let Some(result) = rpc_response_result(&value, id, method) {
                return result;
            }
        }
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        let _ = self
            .post(json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await?;
        Ok(())
    }
}

/// 一条 MCP 连接（可被多个工具共享）。
pub struct McpClient {
    server: String,
    risk: RiskLevel,
    transport: Mutex<Transport>,
    tools_slot: std::sync::Mutex<Vec<McpToolInfo>>,
}

impl McpClient {
    /// 用现成的读写流构造（测试用；`child` 为 `None` 时不会自动 kill 进程）。
    pub fn from_io(
        server: impl Into<String>,
        risk: RiskLevel,
        reader: impl AsyncRead + Unpin + Send + 'static,
        writer: impl AsyncWrite + Unpin + Send + 'static,
        child: Option<Child>,
    ) -> Self {
        #[cfg(windows)]
        let job = child
            .as_ref()
            .and_then(crate::tools::job_object::JobGuard::attach);
        Self {
            server: server.into(),
            risk,
            transport: Mutex::new(Transport {
                child,
                #[cfg(windows)]
                job,
                writer: Some(Box::new(writer)),
                reader: Some(BufReader::new(Box::new(reader))),
                next_id: 0,
                remote: None,
            }),
            tools_slot: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn from_remote(server: impl Into<String>, risk: RiskLevel, remote: RemoteTransport) -> Self {
        Self {
            server: server.into(),
            risk,
            transport: Mutex::new(Transport {
                child: None,
                #[cfg(windows)]
                job: None,
                writer: None,
                reader: None,
                next_id: 0,
                remote: Some(remote),
            }),
            tools_slot: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// 连接一个 MCP server（stdio 启动子进程；http/sse 走远程）并完成握手 + `tools/list`。
    pub async fn connect(config: &McpServerConfig, timeout: Duration) -> Result<Arc<Self>, String> {
        let kind = config.transport_kind()?;
        let client = match kind {
            McpTransportKind::Stdio => {
                let mut command = Command::new(&config.command);
                command
                    .args(&config.args)
                    .envs(&config.env)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true);
                let mut child = command
                    .spawn()
                    .map_err(|error| format!("启动 MCP server {} 失败: {error}", config.name))?;
                let stdin = child
                    .stdin
                    .take()
                    .ok_or_else(|| format!("MCP server {} 没有 stdin", config.name))?;
                let stdout = child
                    .stdout
                    .take()
                    .ok_or_else(|| format!("MCP server {} 没有 stdout", config.name))?;
                Arc::new(Self::from_io(
                    config.name.clone(),
                    config.risk_level(),
                    stdout,
                    stdin,
                    Some(child),
                ))
            }
            McpTransportKind::Http => {
                let url = config.url.as_deref().unwrap_or("").trim();
                let remote = HttpTransport::new(url, config.headers.clone())?;
                Arc::new(Self::from_remote(
                    config.name.clone(),
                    config.risk_level(),
                    RemoteTransport::Http(remote),
                ))
            }
            McpTransportKind::Sse => {
                let url = config.url.as_deref().unwrap_or("").trim();
                let remote = SseTransport::connect(url, config.headers.clone(), timeout)
                    .await
                    .map_err(|error| format!("连接 MCP server {} 失败: {error}", config.name))?;
                Arc::new(Self::from_remote(
                    config.name.clone(),
                    config.risk_level(),
                    RemoteTransport::Sse(remote),
                ))
            }
        };
        let tools = tokio::time::timeout(timeout, async {
            client.initialize().await?;
            client.fetch_tools().await
        })
        .await
        .map_err(|_| {
            format!(
                "MCP server {} 握手超时（{}s）",
                config.name,
                timeout.as_secs()
            )
        })??;
        client.set_tools(tools);
        Ok(client)
    }

    fn set_tools(&self, tools: Vec<McpToolInfo>) {
        // tools 只在 connect 之后读取；用内部可变性写入（OnceLock 语义）
        let mut slot = self.tools_slot.lock().unwrap_or_else(|e| e.into_inner());
        *slot = tools;
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    pub fn risk(&self) -> RiskLevel {
        self.risk
    }

    /// 已发现的工具（`connect` 之后有效）。
    pub fn tools(&self) -> Vec<McpToolInfo> {
        self.tools_slot
            .lock()
            .map(|slot| slot.clone())
            .unwrap_or_default()
    }

    /// MCP 握手：`initialize` + `notifications/initialized`。
    pub async fn initialize(&self) -> Result<(), String> {
        let _ = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "wind-chalk", "version": env!("CARGO_PKG_VERSION") }
                }),
            )
            .await?;
        self.notify("notifications/initialized", json!({})).await
    }

    /// `tools/list`（不写回 self，由调用方持有）。
    ///
    /// 处理 `nextCursor` 分页循环拉全（最多 50 页防恶意死循环），按工具名去重。
    pub async fn fetch_tools(&self) -> Result<Vec<McpToolInfo>, String> {
        const MAX_PAGES: usize = 50;
        let mut tools: Vec<McpToolInfo> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut cursor: Option<String> = None;
        for _page in 0..MAX_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = self.request("tools/list", params).await?;
            let items = result
                .get("tools")
                .and_then(|tools| tools.as_array())
                .cloned()
                .unwrap_or_default();
            for item in items {
                let Some(name) = item.get("name").and_then(|name| name.as_str()) else {
                    continue;
                };
                if name.is_empty() || !seen.insert(name.to_string()) {
                    continue;
                }
                tools.push(McpToolInfo {
                    name: name.to_string(),
                    description: item
                        .get("description")
                        .and_then(|text| text.as_str())
                        .unwrap_or("")
                        .to_string(),
                    input_schema: item
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                });
            }
            match result
                .get("nextCursor")
                .and_then(|value| value.as_str())
                .filter(|text| !text.is_empty())
            {
                Some(next) => cursor = Some(next.to_string()),
                None => break,
            }
        }
        Ok(tools)
    }

    /// `tools/call`：返回 `(文本输出, is_error)`。
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<(String, bool), String> {
        let result = self
            .request(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await?;
        let is_error = result
            .get("isError")
            .and_then(|flag| flag.as_bool())
            .unwrap_or(false);
        let mut text = String::new();
        if let Some(content) = result.get("content").and_then(|content| content.as_array()) {
            for item in content {
                match item.get("type").and_then(|kind| kind.as_str()) {
                    Some("text") => {
                        text.push_str(
                            item.get("text")
                                .and_then(|text| text.as_str())
                                .unwrap_or(""),
                        );
                        text.push('\n');
                    }
                    Some(other) => {
                        text.push_str(&format!(
                            "[{other} 内容，{} 字节]\n",
                            item.to_string().len()
                        ));
                    }
                    None => {}
                }
            }
        }
        if text.is_empty() {
            text = result.to_string();
        }
        Ok((text.trim_end().to_string(), is_error))
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let mut transport = self.transport.lock().await;
        transport.next_id += 1;
        let id = transport.next_id;
        if let Some(remote) = transport.remote.as_mut() {
            return remote.request(id, method, params).await;
        }
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let writer = transport
            .writer
            .as_mut()
            .ok_or_else(|| "MCP transport 未初始化（缺少 writer）".to_string())?;
        writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .map_err(|error| format!("写入 MCP 请求失败: {error}"))?;
        writer
            .flush()
            .await
            .map_err(|error| format!("flush MCP 请求失败: {error}"))?;
        let reader = transport
            .reader
            .as_mut()
            .ok_or_else(|| "MCP transport 未初始化（缺少 reader）".to_string())?;

        loop {
            let mut buffer = String::new();
            let read = reader
                .read_line(&mut buffer)
                .await
                .map_err(|error| format!("读取 MCP 响应失败: {error}"))?;
            if read == 0 {
                return Err("MCP server 关闭了输出".to_string());
            }
            let trimmed = buffer.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                continue; // 非 JSON 行（server 的日志等）直接忽略
            };
            if value.get("id").and_then(|value| value.as_u64()) != Some(id) {
                continue; // 通知或别的响应
            }
            if let Some(error) = value.get("error") {
                let message = error
                    .get("message")
                    .and_then(|message| message.as_str())
                    .unwrap_or("未知错误");
                return Err(format!("MCP 错误（{method}）: {message}"));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let mut transport = self.transport.lock().await;
        if let Some(remote) = transport.remote.as_mut() {
            return remote.notify(method, params).await;
        }
        let line = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let writer = transport
            .writer
            .as_mut()
            .ok_or_else(|| "MCP transport 未初始化（缺少 writer）".to_string())?;
        writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .map_err(|error| format!("写入 MCP 通知失败: {error}"))?;
        writer
            .flush()
            .await
            .map_err(|error| format!("flush MCP 通知失败: {error}"))
    }
}

/// 一个注册进 `ToolRegistry` 的 MCP 工具。
pub struct McpTool {
    client: Arc<McpClient>,
    server: String,
    tool: McpToolInfo,
    full_name: String,
    risk: RiskLevel,
}

impl McpTool {
    pub fn new(client: Arc<McpClient>, tool: McpToolInfo) -> Self {
        let server = client.server().to_string();
        let full_name = tool_name_for(&server, &tool.name);
        let risk = client.risk();
        Self {
            client,
            server,
            tool,
            full_name,
            risk,
        }
    }
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.full_name
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.full_name.clone(),
            description: format!(
                "[MCP {}] {}",
                self.server,
                if self.tool.description.trim().is_empty() {
                    self.tool.name.clone()
                } else {
                    self.tool.description.clone()
                }
            ),
            parameters: self.tool.input_schema.clone(),
        }
    }

    fn risk(&self) -> RiskLevel {
        self.risk
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let started = std::time::Instant::now();
        let cancelled = ctx.cancel.cancelled();
        tokio::pin!(cancelled);
        let call = self.client.call_tool(&self.tool.name, args);
        let outcome = tokio::select! {
            _ = &mut cancelled => return ToolOutcome::cancelled(),
            result = tokio::time::timeout(ctx.timeout, call) => result,
        };
        match outcome {
            Err(_) => ToolOutcome::timeout(format!(
                "MCP 工具 {} 超过 {} 秒未返回",
                self.full_name,
                ctx.timeout.as_secs()
            )),
            Ok(Err(message)) => ToolOutcome::failed(ErrorCode::Internal, message),
            Ok(Ok((text, is_error))) => {
                let duration_ms = started.elapsed().as_millis() as u64;
                if is_error {
                    ToolOutcome {
                        status: ToolStatus::Failed,
                        output: text,
                        truncated: false,
                        duration_ms,
                        error_code: Some(ErrorCode::ToolArgs),
                    }
                } else {
                    let mut outcome = ToolOutcome::ok(text);
                    outcome.duration_ms = duration_ms;
                    outcome
                }
            }
        }
    }
}

/// 连接一个 server 并把它的工具包装成 `Tool`（失败返回警告文本，不 panic）。
pub async fn connect_server_tools(
    config: &McpServerConfig,
    timeout: Duration,
) -> Result<Vec<Arc<dyn Tool>>, String> {
    let client = McpClient::connect(config, timeout).await?;
    let tools = client
        .tools()
        .into_iter()
        .map(|tool| Arc::new(McpTool::new(client.clone(), tool)) as Arc<dyn Tool>)
        .collect();
    Ok(tools)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[test]
    fn config_parses_servers_object_array_and_rejects_bad_names() {
        let configs = parse_mcp_config(
            r#"{"servers":[{"name":"fs","command":"npx","args":["-y","@mcp/fs"],"env":{"A":"1"},"risk":"high"}]}"#,
        )
        .unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].name, "fs");
        assert_eq!(configs[0].args, vec!["-y", "@mcp/fs"]);
        assert_eq!(configs[0].env.get("A").map(String::as_str), Some("1"));
        assert_eq!(configs[0].risk_level(), RiskLevel::High);
        assert!(configs[0].is_enabled());

        let configs = parse_mcp_config(r#"[{"name":"demo","command":"x"}]"#).unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].risk_level(), RiskLevel::Medium, "默认 medium");

        assert!(parse_mcp_config("").unwrap().is_empty());
        assert!(parse_mcp_config(r#"{"servers":[{"name":"bad name","command":"x"}]}"#).is_err());
        assert!(parse_mcp_config(r#"{"servers":[{"name":"ok","command":""}]}"#).is_err());
        assert!(parse_mcp_config("not json").is_err());
        assert!(
            parse_mcp_config(r#"{"servers":[{"name":"a__b","command":"x"}]}"#).is_err(),
            "server 名不能包含连续下划线"
        );
    }

    #[test]
    fn tool_names_use_mcp_prefix() {
        assert_eq!(tool_name_for("fs", "read_file"), "mcp__fs__read_file");
    }

    /// 内存里的假 MCP server：按行读 JSON-RPC 请求并按行回 JSON 响应。
    async fn spawn_mock_server(
        mut reader: impl AsyncRead + Unpin,
        mut writer: impl AsyncWrite + Unpin,
        fail_tool: bool,
    ) {
        let mut reader = BufReader::new(&mut reader);
        let mut line = String::new();
        loop {
            line.clear();
            let Ok(read) = reader.read_line(&mut line).await else {
                break;
            };
            if read == 0 {
                break;
            }
            let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            let method = value.get("method").and_then(|m| m.as_str()).unwrap_or("");
            let id = value.get("id").cloned();
            if id.is_none() {
                continue; // 通知
            }
            let result = match method {
                "initialize" => json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "mock", "version": "0.1" }
                }),
                "tools/list" => json!({
                    "tools": [
                        { "name": "echo", "description": "回显文本", "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } } } },
                        { "name": "broken", "description": "故意报错" }
                    ]
                }),
                "tools/call" => {
                    let name = value["params"]["name"].as_str().unwrap_or("");
                    let text = value["params"]["arguments"]["text"].as_str().unwrap_or("");
                    if name == "broken" && fail_tool {
                        json!({ "isError": true, "content": [{ "type": "text", "text": "工具内部错误" }] })
                    } else {
                        json!({ "content": [{ "type": "text", "text": format!("echo: {text}") }] })
                    }
                }
                other => {
                    let error = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("unknown method {other}") } });
                    let _ = writer.write_all(format!("{error}\n").as_bytes()).await;
                    let _ = writer.flush().await;
                    continue;
                }
            };
            let response = json!({ "jsonrpc": "2.0", "id": id, "result": result });
            if writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
            let _ = writer.flush().await;
        }
    }

    async fn connected_client() -> Arc<McpClient> {
        let (client_in, server_out) = duplex(8192);
        let (server_in, client_out) = duplex(8192);
        tokio::spawn(spawn_mock_server(server_in, server_out, true));
        let client = Arc::new(McpClient::from_io(
            "demo",
            RiskLevel::Low,
            client_in,
            client_out,
            None,
        ));
        client.initialize().await.unwrap();
        let tools = client.fetch_tools().await.unwrap();
        client.set_tools(tools);
        client
    }

    #[tokio::test]
    async fn initialize_lists_tools_and_calls_them() {
        let client = connected_client().await;
        let tools = client.tools();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, "echo");
        assert_eq!(tools[0].description, "回显文本");
        assert_eq!(
            tools[0].input_schema["properties"]["text"]["type"],
            "string"
        );
        assert_eq!(tools[1].name, "broken");
        assert_eq!(client.server(), "demo");

        // 正常调用
        let tool = McpTool::new(client.clone(), tools[0].clone());
        assert_eq!(tool.name(), "mcp__demo__echo");
        assert_eq!(tool.risk(), RiskLevel::Low);
        let spec = tool.spec();
        assert_eq!(spec.name, "mcp__demo__echo");
        assert!(spec.description.contains("[MCP demo]"));
        assert!(spec.description.contains("回显文本"));
        let ctx =
            ToolContext::new(std::env::current_dir().unwrap()).with_timeout(Duration::from_secs(5));
        let outcome = tool.call(&ctx, json!({ "text": "你好" })).await;
        assert_eq!(outcome.status, ToolStatus::Ok);
        assert_eq!(outcome.output, "echo: 你好");

        // isError → Failed（错误文本保留给模型）
        let broken = McpTool::new(client.clone(), tools[1].clone());
        let outcome = broken.call(&ctx, json!({})).await;
        assert_eq!(outcome.status, ToolStatus::Failed);
        assert_eq!(outcome.error_code, Some(ErrorCode::ToolArgs));
        assert!(outcome.output.contains("工具内部错误"));
    }

    #[tokio::test]
    async fn server_closing_output_is_an_error_not_a_hang() {
        let (client_in, server_out) = duplex(4096);
        let (server_in, client_out) = duplex(4096);
        drop(server_out);
        drop(server_in);
        let client = McpClient::from_io("dead", RiskLevel::Low, client_in, client_out, None);
        let error = client.fetch_tools().await.unwrap_err();
        assert!(error.contains("关闭") || error.contains("失败"), "{error}");
    }

    #[tokio::test]
    async fn connect_runs_a_real_mcp_process_when_node_is_available() {
        // 用 node 写一个 10 行的最小 MCP server；没有 node 就跳过（CI 无 node 时不失败）。
        let has_node = std::process::Command::new("node")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !has_node {
            return;
        }
        let script = r#"
const readline = require('readline');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  if (req.id === undefined) return;
  let result = {};
  if (req.method === 'initialize') result = { protocolVersion: '2024-11-05', capabilities: { tools: {} } };
  else if (req.method === 'tools/list') result = { tools: [{ name: 'shout', description: '转大写', inputSchema: { type: 'object', properties: { text: { type: 'string' } } } }] };
  else if (req.method === 'tools/call') result = { content: [{ type: 'text', text: String(req.params.arguments.text || '').toUpperCase() }] };
  process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: req.id, result }) + '\n');
});
"#;
        let config = McpServerConfig {
            name: "node-demo".into(),
            command: "node".into(),
            args: vec!["-e".into(), script.into()],
            env: BTreeMap::new(),
            url: None,
            transport: None,
            headers: BTreeMap::new(),
            risk: Some("low".into()),
            enabled: Some(true),
        };
        let tools = connect_server_tools(&config, Duration::from_secs(10))
            .await
            .expect("应能连上 node 版 MCP server");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "mcp__node-demo__shout");
        assert_eq!(tools[0].risk(), RiskLevel::Low);
        let ctx =
            ToolContext::new(std::env::current_dir().unwrap()).with_timeout(Duration::from_secs(5));
        let outcome = tools[0].call(&ctx, json!({ "text": "hello" })).await;
        assert_eq!(outcome.status, ToolStatus::Ok, "{}", outcome.output);
        assert_eq!(outcome.output, "HELLO");
        // 进程随 client 一起回收（不 panic 即算通过）
        drop(tools);
    }
}

#[cfg(test)]
mod remote_tests {
    use super::*;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    use axum::response::IntoResponse;
    use futures_util::stream::StreamExt;
    use serde_json::json;

    fn mcp_result(method: &str, req: &Value) -> Value {
        match method {
            "initialize" => json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": { "tools": {} }
            }),
            "tools/list" => json!({
                "tools": [{
                    "name": "shout",
                    "description": "转大写",
                    "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } } }
                }]
            }),
            "tools/call" => json!({
                "content": [{
                    "type": "text",
                    "text": req["params"]["arguments"]["text"]
                        .as_str()
                        .unwrap_or("")
                        .to_uppercase()
                }]
            }),
            _ => json!({}),
        }
    }

    #[tokio::test]
    async fn remote_http_mcp_connects_lists_and_calls_with_headers() {
        let app = axum::Router::new().route(
            "/mcp",
            axum::routing::post(
                |headers: HeaderMap, axum::Json(req): axum::Json<Value>| async move {
                    let auth_ok = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        == Some("Bearer test-token");
                    if !auth_ok {
                        return (StatusCode::UNAUTHORIZED, "missing auth").into_response();
                    }
                    let method = req
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let Some(id) = req.get("id").cloned() else {
                        return (StatusCode::ACCEPTED, HeaderMap::new(), String::new())
                            .into_response();
                    };
                    let result = mcp_result(&method, &req);
                    let mut response_headers = HeaderMap::new();
                    response_headers.insert("mcp-session-id", HeaderValue::from_static("sess-1"));
                    if method == "tools/call" {
                        // 流式响应走 SSE 编码
                        response_headers.insert(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("text/event-stream"),
                        );
                        let body = format!(
                            "event: message\ndata: {}\n\n",
                            json!({ "jsonrpc": "2.0", "id": id, "result": result })
                        );
                        (StatusCode::OK, response_headers, body).into_response()
                    } else {
                        response_headers.insert(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        );
                        (
                            StatusCode::OK,
                            response_headers,
                            axum::Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                        )
                            .into_response()
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let config = McpServerConfig {
            name: "http-demo".into(),
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            url: Some(format!("http://{addr}/mcp")),
            transport: Some("http".into()),
            headers: BTreeMap::from([(
                "Authorization".to_string(),
                "Bearer test-token".to_string(),
            )]),
            risk: Some("low".into()),
            enabled: Some(true),
        };
        let tools = connect_server_tools(&config, Duration::from_secs(10))
            .await
            .expect("应能连上 HTTP MCP server");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "mcp__http-demo__shout");
        let ctx =
            ToolContext::new(std::env::current_dir().unwrap()).with_timeout(Duration::from_secs(5));
        let outcome = tools[0].call(&ctx, json!({ "text": "hello" })).await;
        assert_eq!(outcome.status, ToolStatus::Ok, "{}", outcome.output);
        assert!(outcome.output.contains("HELLO"), "{}", outcome.output);
    }

    type SseState = Arc<Mutex<Option<mpsc::Sender<String>>>>;

    #[tokio::test]
    async fn remote_sse_mcp_connects_lists_and_calls() {
        let state: SseState = Arc::new(Mutex::new(None));
        let app = axum::Router::new()
            .route(
                "/sse",
                axum::routing::get(|State(state): State<SseState>| async move {
                    let (tx, rx) = mpsc::channel::<String>(32);
                    *state.lock().await = Some(tx);
                    let first = futures_util::stream::once(async {
                        Ok::<Bytes, std::io::Error>(Bytes::from(
                            "event: endpoint\ndata: /messages?sessionId=s1\r\n\r\n",
                        ))
                    });
                    let rest = futures_util::stream::unfold(rx, |mut rx| async move {
                        rx.recv()
                            .await
                            .map(|text| (Ok::<Bytes, std::io::Error>(Bytes::from(text)), rx))
                    });
                    let mut response_headers = HeaderMap::new();
                    response_headers.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("text/event-stream"),
                    );
                    (
                        StatusCode::OK,
                        response_headers,
                        axum::body::Body::from_stream(first.chain(rest)),
                    )
                        .into_response()
                }),
            )
            .route(
                "/messages",
                axum::routing::post(
                    |State(state): State<SseState>, axum::Json(req): axum::Json<Value>| async move {
                        let Some(id) = req.get("id").cloned() else {
                            return StatusCode::ACCEPTED;
                        };
                        let method = req
                            .get("method")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let result = mcp_result(&method, &req);
                        let event = format!(
                            "event: message\ndata: {}\n\n",
                            json!({ "jsonrpc": "2.0", "id": id, "result": result })
                        );
                        if let Some(tx) = state.lock().await.clone() {
                            let _ = tx.send(event).await;
                        }
                        StatusCode::ACCEPTED
                    },
                ),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let config = McpServerConfig {
            name: "sse-demo".into(),
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            url: Some(format!("http://{addr}/sse")),
            transport: Some("sse".into()),
            headers: BTreeMap::new(),
            risk: Some("medium".into()),
            enabled: Some(true),
        };
        let tools = connect_server_tools(&config, Duration::from_secs(10))
            .await
            .expect("应能连上 SSE MCP server");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "mcp__sse-demo__shout");
        let ctx =
            ToolContext::new(std::env::current_dir().unwrap()).with_timeout(Duration::from_secs(5));
        let outcome = tools[0].call(&ctx, json!({ "text": "world" })).await;
        assert_eq!(outcome.status, ToolStatus::Ok, "{}", outcome.output);
        assert!(outcome.output.contains("WORLD"), "{}", outcome.output);
    }

    #[test]
    fn validates_remote_transport_configs() {
        let configs = parse_mcp_config(
            r#"{"servers":[
                {"name":"remote","url":"https://example.com/mcp"},
                {"name":"sse","url":"https://example.com/sse","transport":"sse","headers":{"Authorization":"Bearer x"}},
                {"name":"stdio-explicit","command":"node","transport":"stdio"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(configs[0].transport_kind().unwrap(), McpTransportKind::Http);
        assert_eq!(configs[1].transport_kind().unwrap(), McpTransportKind::Sse);
        assert_eq!(
            configs[2].transport_kind().unwrap(),
            McpTransportKind::Stdio
        );
        assert!(parse_mcp_config(r#"{"servers":[{"name":"bad","url":"ftp://x"}]}"#).is_err());
        assert!(
            parse_mcp_config(r#"{"servers":[{"name":"bad","command":"node","url":"https://x"}]}"#)
                .is_err()
        );
        assert!(parse_mcp_config(r#"{"servers":[{"name":"bad"}]}"#).is_err());
        assert!(
            parse_mcp_config(r#"{"servers":[{"name":"bad","url":"https://x","transport":"ws"}]}"#)
                .is_err()
        );
    }
}
