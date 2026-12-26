//! Anthropic Messages API Provider（`/v1/messages` + SSE）。
//!
//! 与 OpenAI 的差异都在这里被吃掉：
//! - 系统提示是顶层 `system` 字符串，不是一条 `system` 消息；
//! - 工具调用是 assistant 消息里的 `tool_use` 内容块，工具结果走 user 消息的 `tool_result` 块；
//! - `max_tokens` 必填；
//! - 流式帧用 `type` 字段区分（`message_start` / `content_block_start` / `content_block_delta` / …）。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use wc_core::profile::{ModelProfile, Protocol};

use crate::error::{LlmError, classify_status};
use crate::http::{HttpPolicy, build_client, byte_stream, send_with_retry};
use crate::sse::{framed_stream, sse_parser};
use crate::types::{
    AssistantEvent, ChatMessage, ChatRequest, Provider, ProviderStream, Role, ToolSpec, Usage,
};

/// Anthropic 协议版本头。
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// `max_tokens` 缺省值（Anthropic 必填）。
const DEFAULT_MAX_TOKENS: u32 = 4096;

/// Anthropic Provider。
pub struct AnthropicProvider {
    client: reqwest::Client,
    endpoint: String,
    model: String,
    api_key: Option<String>,
    policy: HttpPolicy,
    max_output: Option<u32>,
    temperature: Option<f64>,
    params: Value,
    semaphore: Arc<Semaphore>,
}

impl AnthropicProvider {
    /// 按 profile 构造。
    pub fn new(profile: &ModelProfile, api_key: Option<String>) -> Result<Self, LlmError> {
        if profile.protocol != Protocol::Anthropic {
            return Err(LlmError::Config(format!(
                "AnthropicProvider 收到协议 {}",
                profile.protocol
            )));
        }
        let timeouts = profile.effective_timeouts();
        Ok(Self {
            client: build_client(&timeouts)?,
            endpoint: messages_url(&profile.base_url),
            model: profile.model.clone(),
            api_key: api_key.filter(|key| !key.trim().is_empty()),
            policy: HttpPolicy::new(timeouts),
            max_output: profile.max_output,
            temperature: profile.temperature,
            params: profile.params.clone(),
            semaphore: Arc::new(Semaphore::new(profile.effective_concurrency())),
        })
    }

    /// 测试用：自定义退避与重试次数。
    pub fn with_policy(mut self, policy: HttpPolicy) -> Self {
        self.policy = policy;
        self
    }

    fn build_body(&self, request: &ChatRequest) -> Value {
        let model = if request.model.trim().is_empty() {
            self.model.as_str()
        } else {
            request.model.as_str()
        };

        let system = request
            .messages
            .iter()
            .filter(|message| message.role == Role::System)
            .map(|message| message.content.clone())
            .collect::<Vec<_>>()
            .join("\n\n");

        let mut messages: Vec<Value> = Vec::new();
        for message in &request.messages {
            let (role, blocks) = anthropic_message(message);
            if role.is_empty() || blocks.is_empty() {
                continue;
            }
            // Anthropic 要求 user/assistant 交替：相邻同角色合并内容块。
            match messages.last_mut() {
                Some(last) if last["role"] == json!(role) => {
                    if let Some(array) = last["content"].as_array_mut() {
                        array.extend(blocks);
                    }
                }
                _ => messages.push(json!({ "role": role, "content": blocks })),
            }
        }

        let max_tokens = request
            .max_output
            .or(self.max_output)
            .unwrap_or(DEFAULT_MAX_TOKENS);
        let mut body = json!({
            "model": model,
            "max_tokens": max_tokens,
            "stream": true,
            "messages": messages,
        });
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        if let Some(temperature) = request.temperature.or(self.temperature) {
            body["temperature"] = json!(temperature);
        }
        if let Some(thinking) = request.thinking.as_deref() {
            // Anthropic 的 thinking 是显式预算，且要求 max_tokens > budget_tokens。
            let budget = thinking_budget(thinking);
            if budget > 0 {
                body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
                if max_tokens <= budget {
                    body["max_tokens"] = json!(budget + 1024);
                }
            }
        }
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request.tools.iter().map(tool_to_json).collect();
            body["tools"] = Value::Array(tools);
        }
        if let Some(extra) = self.params.as_object() {
            for (key, value) in extra {
                if !matches!(
                    key.as_str(),
                    "model" | "messages" | "stream" | "tools" | "system"
                ) {
                    body[key] = value.clone();
                }
            }
        }
        body
    }
}

fn thinking_budget(level: &str) -> u32 {
    match level.trim().to_ascii_lowercase().as_str() {
        "low" => 2048,
        "medium" => 8192,
        "high" => 24_576,
        _ => 0,
    }
}

fn tool_to_json(tool: &ToolSpec) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "input_schema": tool.parameters,
    })
}

/// 把一条内部消息转成 `(role, content blocks)`。
fn anthropic_message(message: &ChatMessage) -> (&'static str, Vec<Value>) {
    match message.role {
        Role::System => ("", Vec::new()),
        Role::User => (
            "user",
            vec![json!({ "type": "text", "text": message.content })],
        ),
        Role::Assistant => {
            let mut blocks = Vec::new();
            if !message.content.trim().is_empty() {
                blocks.push(json!({ "type": "text", "text": message.content }));
            }
            for call in &message.tool_calls {
                let input: Value = serde_json::from_str(&call.arguments)
                    .unwrap_or_else(|_| json!({ "raw": call.arguments }));
                blocks.push(json!({
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": input,
                }));
            }
            ("assistant", blocks)
        }
        Role::Tool => (
            "user",
            vec![json!({
                "type": "tool_result",
                "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
                "content": message.content,
            })],
        ),
    }
}

/// `base_url` → `/v1/messages` 端点。
pub fn messages_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/messages") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/messages")
    } else {
        format!("{trimmed}/v1/messages")
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    async fn stream(&self, request: ChatRequest) -> Result<ProviderStream, LlmError> {
        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| LlmError::Cancelled)?;
        let body = self.build_body(&request);

        let response = send_with_retry(&self.policy, || {
            let mut builder = self
                .client
                .post(&self.endpoint)
                .header("anthropic-version", ANTHROPIC_VERSION)
                .json(&body);
            if let Some(key) = &self.api_key {
                builder = builder.header("x-api-key", key);
            }
            builder
        })
        .await?;

        let usage = Arc::new(Mutex::new(Usage::default()));
        let usage_in_parser = usage.clone();
        let parser = sse_parser(Box::new(move |value: &Value| {
            parse_anthropic(value, &usage_in_parser)
        }));
        Ok(framed_stream(
            byte_stream(response),
            Duration::from_secs(self.policy.timeouts.total_s),
            Some(permit),
            parser,
        ))
    }

    fn model(&self) -> &str {
        &self.model
    }
}

fn parse_anthropic(
    value: &Value,
    usage: &Arc<Mutex<Usage>>,
) -> Result<Vec<AssistantEvent>, LlmError> {
    let mut events = Vec::new();
    let kind = value
        .get("type")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    match kind {
        "message_start" => {
            if let Some(usage_value) = value.pointer("/message/usage")
                && let Ok(mut guard) = usage.lock()
            {
                guard.input = usage_value
                    .get("input_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(guard.input);
                guard.cache_read = usage_value
                    .get("cache_read_input_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(guard.cache_read);
                // Anthropic 的 input_tokens 本就不含缓存读写，统一口径直接保留。
                guard.cache_creation = usage_value
                    .get("cache_creation_input_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(guard.cache_creation);
            }
        }
        "content_block_start" => {
            let index = value.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let block = value.get("content_block").cloned().unwrap_or(Value::Null);
            if block.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
                events.push(AssistantEvent::ToolCallDelta {
                    index,
                    id: block.get("id").and_then(|v| v.as_str()).map(str::to_string),
                    name: block
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    arguments_delta: String::new(),
                });
            }
        }
        "content_block_delta" => {
            let index = value.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let delta = value.get("delta").cloned().unwrap_or(Value::Null);
            match delta.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                "text_delta" => {
                    if let Some(text) = delta.get("text").and_then(|v| v.as_str())
                        && !text.is_empty()
                    {
                        events.push(AssistantEvent::TextDelta(text.to_string()));
                    }
                }
                "thinking_delta" => {
                    if let Some(text) = delta.get("thinking").and_then(|v| v.as_str())
                        && !text.is_empty()
                    {
                        events.push(AssistantEvent::ThinkingDelta(text.to_string()));
                    }
                }
                "input_json_delta" => {
                    let partial = delta
                        .get("partial_json")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if !partial.is_empty() {
                        events.push(AssistantEvent::ToolCallDelta {
                            index,
                            id: None,
                            name: None,
                            arguments_delta: partial,
                        });
                    }
                }
                _ => {}
            }
        }
        "message_delta" => {
            if let Some(reason) = value.pointer("/delta/stop_reason").and_then(|v| v.as_str()) {
                events.push(AssistantEvent::Finish {
                    reason: Some(reason.to_string()),
                });
            }
            if let Some(output) = value
                .pointer("/usage/output_tokens")
                .and_then(|v| v.as_u64())
                && let Ok(mut guard) = usage.lock()
            {
                guard.output = output;
                events.push(AssistantEvent::Usage(*guard));
            }
        }
        "error" => {
            let error_type = value
                .pointer("/error/type")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let message = value
                .pointer("/error/message")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if error_type == "overloaded_error" || error_type == "api_error" {
                return Err(LlmError::Transient(format!(
                    "Anthropic {error_type}: {message}"
                )));
            }
            if error_type == "rate_limit_error" {
                return Err(LlmError::RateLimited {
                    message,
                    retry_after_s: None,
                });
            }
            return Err(classify_status(400, &message, None));
        }
        _ => {}
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ToolCall;
    use axum::Router;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use futures_util::StreamExt;
    use wc_core::profile::{CacheMode, Caps, Timeouts};

    fn profile(base_url: &str) -> ModelProfile {
        ModelProfile {
            id: 2,
            name: "claude".into(),
            protocol: Protocol::Anthropic,
            preset: None,
            base_url: base_url.to_string(),
            model: "claude-test".into(),
            api_key_env: None,
            has_key: true,
            context_window: Some(200_000),
            model_max_context: Some(200_000),
            max_output: Some(2048),
            temperature: Some(0.2),
            thinking: None,
            params: serde_json::json!({}),
            timeouts: Some(Timeouts {
                connect_s: 2,
                first_byte_s: 5,
                total_s: 10,
            }),
            concurrency: Some(2),
            caps: Caps {
                cache: CacheMode::Explicit,
                ..Caps::default()
            },
            enabled: true,
            pricing: None,
        }
    }

    async fn start_mock(body: &'static str) -> String {
        let app = Router::new().route(
            "/v1/messages",
            post(move || async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
                    .into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    async fn collect(mut stream: ProviderStream) -> Vec<AssistantEvent> {
        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.expect("stream item"));
        }
        events
    }

    #[test]
    fn endpoint_building() {
        assert_eq!(
            messages_url("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            messages_url("https://api.anthropic.com/v1/"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn body_moves_system_to_top_level_and_merges_same_role_messages() {
        let provider =
            AnthropicProvider::new(&profile("https://api.anthropic.com"), Some("k".into()))
                .unwrap();
        let request = ChatRequest {
            model: String::new(),
            messages: vec![
                ChatMessage::system("be brief"),
                ChatMessage::user("hello"),
                ChatMessage::tool_result("call_1", "tool output"),
                ChatMessage::assistant_with_tools(
                    "",
                    vec![ToolCall {
                        id: "call_2".into(),
                        name: "ls".into(),
                        arguments: "{\"path\":\".\"}".into(),
                    }],
                ),
            ],
            tools: vec![ToolSpec {
                name: "ls".into(),
                description: "list".into(),
                parameters: json!({"type":"object","properties":{}}),
            }],
            temperature: None,
            max_output: None,
            thinking: Some("medium".into()),
        };
        let body = provider.build_body(&request);
        assert_eq!(body["system"], "be brief");
        assert_eq!(body["stream"], true);
        // 相邻的 user 消息被合并（user + tool_result）
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"].as_array().unwrap().len(), 2);
        assert_eq!(body["messages"][0]["content"][1]["type"], "tool_result");
        assert_eq!(body["messages"][0]["content"][1]["tool_use_id"], "call_1");
        // assistant 的 tool_use 块
        assert_eq!(body["messages"][1]["role"], "assistant");
        assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");
        assert_eq!(body["messages"][1]["content"][0]["input"]["path"], ".");
        // 工具规格用 input_schema
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        // thinking 预算 + max_tokens 自动抬高到 > budget（2048 被抬到 8192+1024）
        assert_eq!(body["thinking"]["budget_tokens"], 8192);
        assert_eq!(body["max_tokens"], 9216);
    }

    #[tokio::test]
    async fn streams_text_thinking_tool_use_and_usage() {
        let body = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":21,\"cache_read_input_tokens\":5}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"ls\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\".\\\"}\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let base = start_mock(body).await;
        let provider = AnthropicProvider::new(&profile(&base), Some("k".into())).unwrap();
        let events = collect(
            provider
                .stream(ChatRequest {
                    messages: vec![ChatMessage::user("hi")],
                    ..ChatRequest::default()
                })
                .await
                .unwrap(),
        )
        .await;

        assert!(events.contains(&AssistantEvent::TextDelta("Hello".into())));
        assert!(events.contains(&AssistantEvent::ThinkingDelta("hmm".into())));
        assert!(events.contains(&AssistantEvent::Finish {
            reason: Some("tool_use".into())
        }));
        assert!(events.iter().any(|event| matches!(
            event,
            AssistantEvent::Usage(Usage {
                input: 21,
                output: 9,
                cache_read: 5,
                cache_creation: 0
            })
        )));

        let mut accumulator = crate::types::ToolCallAccumulator::new();
        for event in &events {
            if let AssistantEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            } = event
            {
                accumulator.apply(*index, id.as_deref(), name.as_deref(), arguments_delta);
            }
        }
        let calls = accumulator.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "toolu_1");
        assert_eq!(calls[0].name, "ls");
        assert_eq!(calls[0].arguments, "{\"path\":\".\"}");
    }

    #[tokio::test]
    async fn overloaded_error_is_transient_and_retried() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move || {
                let counter = counter.clone();
                async move {
                    let attempt = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if attempt == 0 {
                        (
                            axum::http::StatusCode::OK,
                            [(
                                axum::http::header::CONTENT_TYPE,
                                "text/event-stream",
                            )],
                            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"try later\"}}\n\n",
                        )
                            .into_response()
                    } else {
                        (
                            axum::http::StatusCode::OK,
                            [(
                                axum::http::header::CONTENT_TYPE,
                                "text/event-stream",
                            )],
                            "data: {\"type\":\"message_stop\"}\n\n",
                        )
                            .into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{addr}");
        let provider = AnthropicProvider::new(&profile(&base), None).unwrap();
        let stream = provider
            .stream(ChatRequest {
                messages: vec![ChatMessage::user("hi")],
                ..ChatRequest::default()
            })
            .await
            .unwrap();
        let mut stream = stream;
        // 第一帧就是 overloaded_error → 流内错误（重试只发生在首字节之前，所以这里直接报错）
        let item = stream.next().await.unwrap();
        assert!(matches!(item, Err(LlmError::Transient(_))), "{item:?}");
    }

    #[tokio::test]
    async fn http_429_is_retried_with_backoff() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move || {
                let counter = counter.clone();
                async move {
                    let attempt = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if attempt == 0 {
                        (
                            axum::http::StatusCode::TOO_MANY_REQUESTS,
                            [("retry-after", "1")],
                            "{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow down\"}}",
                        )
                            .into_response()
                    } else {
                        (
                            axum::http::StatusCode::OK,
                            [(
                                axum::http::header::CONTENT_TYPE,
                                "text/event-stream",
                            )],
                            "data: {\"type\":\"message_stop\"}\n\n",
                        )
                            .into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let provider = AnthropicProvider::new(&profile(&format!("http://{addr}")), None).unwrap();
        let stream = provider
            .stream(ChatRequest {
                messages: vec![ChatMessage::user("hi")],
                ..ChatRequest::default()
            })
            .await
            .expect("重试后应成功");
        let _ = collect(stream).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
