//! OpenAI 兼容协议 Provider（`/chat/completions` + SSE 流式 + 工具调用）。
//!
//! 覆盖云端（DeepSeek / Moonshot / 智谱 等）与本地运行时（llama.cpp `llama-server`、
//! Ollama `/v1`、vLLM、LM Studio）——它们都提供 OpenAI 兼容端点。
//!
//! 本地相关行为（§4.8.1）：
//! - 空 `api_key` 合法（不发 `Authorization` 头）；
//! - `profile.params`（如 `num_ctx`）原样并入请求体顶层；
//! - 超时按 profile（本地默认 5s / 120s / 300s）；
//! - 并发由 profile 的 concurrency 控制（本地默认 1）。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use wc_core::profile::{ModelProfile, Protocol, Timeouts};

use crate::error::{LlmError, classify_status};
use crate::types::{AssistantEvent, ChatMessage, ChatRequest, Provider, ProviderStream, Usage};

/// 错误响应体最多读这么多字节（防止上游把大页面塞回来）。
const MAX_ERROR_BODY: usize = 8 * 1024;

/// 默认重试次数（首字节之前的失败）。
const DEFAULT_MAX_RETRIES: usize = 3;

/// OpenAI 兼容 Provider。
pub struct OpenAiProvider {
    client: reqwest::Client,
    endpoint: String,
    model: String,
    api_key: Option<String>,
    timeouts: Timeouts,
    params: Value,
    max_output: Option<u32>,
    temperature: Option<f64>,
    semaphore: Arc<Semaphore>,
    backoff_base: Duration,
    max_retries: usize,
}

impl OpenAiProvider {
    /// 按 profile 构造 provider。`api_key` 为空/None 时不发认证头（本地端点）。
    pub fn new(profile: &ModelProfile, api_key: Option<String>) -> Result<Self, LlmError> {
        if profile.protocol != Protocol::OpenAi {
            return Err(LlmError::Config(format!(
                "协议 {} 在 M1 尚未实现（计划 M2）",
                profile.protocol
            )));
        }
        let timeouts = profile.effective_timeouts();
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(timeouts.connect_s))
            .build()
            .map_err(|error| LlmError::Config(format!("构建 HTTP 客户端失败: {error}")))?;

        Ok(Self {
            client,
            endpoint: chat_completions_url(&profile.base_url),
            model: profile.model.clone(),
            api_key: api_key.filter(|key| !key.trim().is_empty()),
            timeouts,
            params: profile.params.clone(),
            max_output: profile.max_output,
            temperature: profile.temperature,
            semaphore: Arc::new(Semaphore::new(profile.effective_concurrency())),
            backoff_base: Duration::from_secs(1),
            max_retries: DEFAULT_MAX_RETRIES,
        })
    }

    /// 重试退避基数（测试用，默认 1s）。
    pub fn with_backoff_base(mut self, base: Duration) -> Self {
        self.backoff_base = base;
        self
    }

    /// 最大重试次数（默认 3）。
    pub fn with_max_retries(mut self, retries: usize) -> Self {
        self.max_retries = retries;
        self
    }

    /// 当前可用并发数（诊断用）。
    pub fn available_permits(&self) -> usize {
        self.semaphore.available_permits()
    }

    fn build_body(&self, request: &ChatRequest) -> Value {
        let model = if request.model.trim().is_empty() {
            self.model.as_str()
        } else {
            request.model.as_str()
        };
        let messages: Vec<Value> = request.messages.iter().map(message_to_json).collect();
        let mut body = json!({
            "model": model,
            "stream": true,
            "messages": messages,
        });

        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.parameters,
                        }
                    })
                })
                .collect();
            body["tools"] = Value::Array(tools);
            body["tool_choice"] = json!("auto");
        }

        if let Some(temperature) = request.temperature.or(self.temperature) {
            body["temperature"] = json!(temperature);
        }
        if let Some(max_output) = request.max_output.or(self.max_output) {
            body["max_tokens"] = json!(max_output);
        }
        // 思考链强度：OpenAI 兼容端点用 reasoning_effort（low/medium/high）；none/off 不发。
        if let Some(thinking) = request.thinking.as_deref() {
            let effort = match thinking.trim().to_ascii_lowercase().as_str() {
                "low" | "minimal" => Some("low"),
                "medium" => Some("medium"),
                "high" | "xhigh" | "max" => Some("high"),
                _ => None,
            };
            if let Some(effort) = effort {
                body["reasoning_effort"] = json!(effort);
            }
        }
        // profile.params（num_ctx 等）原样并入顶层；不覆盖我们显式设置的字段。
        if let Some(extra) = self.params.as_object() {
            for (key, value) in extra {
                if !matches!(key.as_str(), "model" | "messages" | "stream" | "tools") {
                    body[key] = value.clone();
                }
            }
        }
        body
    }

    async fn send_once(&self, body: &Value) -> Result<reqwest::Response, LlmError> {
        let mut builder = self.client.post(&self.endpoint).json(body);
        if let Some(key) = &self.api_key {
            builder = builder.bearer_auth(key);
        }
        let response = match tokio::time::timeout(
            Duration::from_secs(self.timeouts.first_byte_s),
            builder.send(),
        )
        .await
        {
            Err(_) => {
                return Err(LlmError::Transient(format!(
                    "首字节超时（{}s）",
                    self.timeouts.first_byte_s
                )));
            }
            Ok(Err(error)) => return Err(transport_error(&error)),
            Ok(Ok(response)) => response,
        };

        let status = response.status().as_u16();
        if (200..300).contains(&status) {
            return Ok(response);
        }
        let retry_after_s = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|text| text.trim().parse::<u64>().ok());
        let body_text = read_limited(response, MAX_ERROR_BODY).await;
        Err(classify_status(status, &body_text, retry_after_s))
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
    async fn stream(&self, request: ChatRequest) -> Result<ProviderStream, LlmError> {
        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| LlmError::Cancelled)?;
        let body = self.build_body(&request);
        let mut permit = Some(permit);
        let mut attempt = 0usize;

        loop {
            attempt += 1;
            match self.send_once(&body).await {
                Ok(response) => {
                    let total = Duration::from_secs(self.timeouts.total_s);
                    let inner: crate::sse::ByteStream =
                        Box::pin(response.bytes_stream().map(|chunk| {
                            chunk.map(|bytes| bytes.to_vec()).map_err(|error| {
                                LlmError::Transient(format!("流读取失败: {error}"))
                            })
                        }));
                    let parser =
                        crate::sse::sse_parser(Box::new(|value: &Value| parse_data(value)));
                    return Ok(crate::sse::framed_stream(
                        inner,
                        total,
                        permit.take(),
                        parser,
                    ));
                }
                Err(error) if error.retryable() && attempt <= self.max_retries => {
                    let delay = retry_delay(&error, self.backoff_base, attempt);
                    tracing::warn!(%error, attempt, ?delay, "模型请求失败，准备重试");
                    tokio::time::sleep(delay).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn model(&self) -> &str {
        &self.model
    }
}

/// `base_url` → `/chat/completions` 端点（已带后缀时不重复拼）。
pub fn chat_completions_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/chat/completions")
    }
}

fn message_to_json(message: &ChatMessage) -> Value {
    let mut value = json!({
        "role": message.role.as_str(),
        "content": message.content,
    });
    if !message.tool_calls.is_empty() {
        let calls: Vec<Value> = message
            .tool_calls
            .iter()
            .map(|call| {
                json!({
                    "id": call.id,
                    "type": "function",
                    "function": { "name": call.name, "arguments": call.arguments },
                })
            })
            .collect();
        value["tool_calls"] = Value::Array(calls);
    }
    if let Some(tool_call_id) = &message.tool_call_id {
        value["tool_call_id"] = json!(tool_call_id);
    }
    value
}

fn transport_error(error: &reqwest::Error) -> LlmError {
    let text = wc_core::redact::scrub_secrets(&error.to_string());
    if error.is_timeout() {
        LlmError::Transient(format!("连接超时: {text}"))
    } else if error.is_connect() {
        LlmError::Transient(format!("连接失败: {text}"))
    } else {
        LlmError::Transient(format!("传输错误: {text}"))
    }
}

async fn read_limited(response: reqwest::Response, limit: usize) -> String {
    let mut collected: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(bytes) = chunk else { break };
        let remaining = limit.saturating_sub(collected.len());
        if remaining == 0 {
            break;
        }
        let take = remaining.min(bytes.len());
        collected.extend_from_slice(&bytes[..take]);
        if collected.len() >= limit {
            break;
        }
    }
    String::from_utf8_lossy(&collected).to_string()
}

fn retry_delay(error: &LlmError, base: Duration, attempt: usize) -> Duration {
    if let LlmError::RateLimited {
        retry_after_s: Some(seconds),
        ..
    } = error
    {
        return Duration::from_secs(*seconds);
    }
    let factor = 1u32 << attempt.min(4).saturating_sub(1);
    base * factor
}

/// 解析一个 `data:` 帧；兼容「200 流里塞 error 对象」的厂商行为。
fn parse_data(value: &Value) -> Result<Vec<AssistantEvent>, LlmError> {
    if let Some(error) = value.get("error") {
        let text = error.to_string();
        // 厂商在 200 流里塞错误对象时，上下文超限同样需要被识别（否则会当成永久失败）。
        match classify_status(400, &text, None) {
            LlmError::ContextOverflow(detail) => return Err(LlmError::ContextOverflow(detail)),
            _ => {
                return Err(LlmError::BadStream(format!(
                    "上游在流里返回错误: {}",
                    wc_core::redact::scrub_secrets(&text)
                )));
            }
        }
    }

    let mut events = Vec::new();
    if let Some(usage) = value.get("usage").filter(|usage| !usage.is_null()) {
        events.push(AssistantEvent::Usage(parse_usage(usage)));
    }
    let Some(choice) = value.get("choices").and_then(|choices| choices.get(0)) else {
        return Ok(events);
    };

    if let Some(delta) = choice.get("delta") {
        if let Some(text) = delta.get("content").and_then(|value| value.as_str())
            && !text.is_empty()
        {
            events.push(AssistantEvent::TextDelta(text.to_string()));
        }
        for key in ["reasoning_content", "reasoning", "thinking"] {
            if let Some(text) = delta.get(key).and_then(|value| value.as_str())
                && !text.is_empty()
            {
                events.push(AssistantEvent::ThinkingDelta(text.to_string()));
            }
        }
        if let Some(calls) = delta.get("tool_calls").and_then(|value| value.as_array()) {
            for (position, call) in calls.iter().enumerate() {
                let index = call
                    .get("index")
                    .and_then(|value| value.as_u64())
                    .map(|value| value as usize)
                    .unwrap_or(position);
                let id = call
                    .get("id")
                    .and_then(|value| value.as_str())
                    .map(str::to_string);
                let function = call.get("function");
                let name = function
                    .and_then(|f| f.get("name"))
                    .and_then(|value| value.as_str())
                    .map(str::to_string);
                let arguments_delta = function
                    .and_then(|f| f.get("arguments"))
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_string();
                events.push(AssistantEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments_delta,
                });
            }
        }
    }
    if let Some(reason) = choice.get("finish_reason").and_then(|value| value.as_str()) {
        events.push(AssistantEvent::Finish {
            reason: Some(reason.to_string()),
        });
    }
    Ok(events)
}

fn parse_usage(usage: &Value) -> Usage {
    let input_total = usage
        .get("prompt_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let output = usage
        .get("completion_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let cache_read = usage
        .get("prompt_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(|value| value.as_u64())
        .or_else(|| {
            // DeepSeek 风格：prompt_cache_hit_tokens
            usage
                .get("prompt_cache_hit_tokens")
                .and_then(|value| value.as_u64())
        })
        .unwrap_or(0);
    let cache_creation = usage
        .get("prompt_tokens_details")
        .and_then(|details| details.get("cache_creation_tokens"))
        .and_then(|value| value.as_u64())
        .or_else(|| {
            usage
                .get("prompt_cache_write_tokens")
                .and_then(|value| value.as_u64())
        })
        .unwrap_or(0);
    // 统一口径：input 只记未命中缓存的输入。
    let input = usage
        .get("prompt_cache_miss_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or_else(|| {
            input_total
                .saturating_sub(cache_read)
                .saturating_sub(cache_creation)
        });
    Usage {
        input,
        output,
        cache_read,
        cache_creation,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ToolCallAccumulator;
    use axum::Router;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wc_core::profile::{CacheMode, Caps, Protocol};

    fn profile_for(base_url: &str) -> ModelProfile {
        ModelProfile {
            id: 1,
            name: "test".into(),
            protocol: Protocol::OpenAi,
            preset: None,
            base_url: base_url.to_string(),
            model: "test-model".into(),
            api_key_env: None,
            has_key: false,
            context_window: Some(32_000),
            model_max_context: Some(32_000),
            max_output: Some(1024),
            temperature: Some(0.1),
            thinking: None,
            params: serde_json::json!({}),
            timeouts: Some(Timeouts {
                connect_s: 2,
                first_byte_s: 5,
                total_s: 10,
            }),
            concurrency: Some(2),
            caps: Caps {
                cache: CacheMode::Automatic,
                ..Caps::default()
            },
            enabled: true,
            pricing: None,
        }
    }

    /// 启动一个本地 mock 服务，返回 base_url。
    async fn start_mock(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{addr}/v1")
    }

    fn sse_handler(body: &'static str) -> Router {
        Router::new().route(
            "/v1/chat/completions",
            post(move || async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
                    .into_response()
            }),
        )
    }

    async fn collect(mut stream: ProviderStream) -> (Vec<AssistantEvent>, Option<LlmError>) {
        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            match item {
                Ok(event) => events.push(event),
                Err(error) => return (events, Some(error)),
            }
        }
        (events, None)
    }

    #[tokio::test]
    async fn streams_text_thinking_tool_calls_usage_and_finish() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking...\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"ls\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\".\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":3}},\"choices\":[]}\n\n",
            "data: [DONE]\n\n",
        );
        let base = start_mock(sse_handler(body)).await;
        let provider = OpenAiProvider::new(&profile_for(&base), None).unwrap();

        let request = ChatRequest {
            model: String::new(),
            messages: vec![ChatMessage::user("hi")],
            tools: vec![],
            temperature: None,
            max_output: None,
            thinking: None,
        };
        let stream = provider.stream(request).await.expect("stream starts");
        let (events, error) = collect(stream).await;
        assert!(error.is_none(), "{error:?}");

        assert!(events.contains(&AssistantEvent::TextDelta("Hello".into())));
        assert!(events.contains(&AssistantEvent::ThinkingDelta("thinking...".into())));
        assert!(events.contains(&AssistantEvent::Usage(Usage {
            input: 8,
            output: 7,
            cache_read: 3,
            cache_creation: 0
        })));
        assert!(events.iter().any(|event| matches!(
            event,
            AssistantEvent::Finish { reason: Some(reason) } if reason == "tool_calls"
        )));

        let mut accumulator = ToolCallAccumulator::new();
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
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].name, "ls");
        assert_eq!(calls[0].arguments, "{\"path\":\".\"}");
    }

    type Captured = Arc<std::sync::Mutex<Option<(Value, Option<String>)>>>;

    #[tokio::test]
    async fn request_body_carries_tools_params_and_no_auth_header_when_key_empty() {
        let seen: Captured = Arc::default();
        let captured = seen.clone();
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                let captured = captured.clone();
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_string);
                    *captured.lock().unwrap() = Some((body, auth));
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
                    )
                        .into_response()
                }
            }),
        );
        let base = start_mock(router).await;

        let mut profile = profile_for(&base);
        profile.params = serde_json::json!({ "num_ctx": 32768 });
        let provider = OpenAiProvider::new(&profile, None).unwrap();
        let request = ChatRequest {
            model: "override-model".into(),
            messages: vec![ChatMessage::system("be brief"), ChatMessage::user("hi")],
            tools: vec![crate::types::ToolSpec {
                name: "ls".into(),
                description: "list files".into(),
                parameters: json!({"type":"object","properties":{}}),
            }],
            temperature: Some(0.5),
            max_output: Some(256),
            thinking: Some("high".into()),
        };
        let stream = provider.stream(request).await.unwrap();
        let (_, error) = collect(stream).await;
        assert!(error.is_none());

        let (body, auth) = seen.lock().unwrap().clone().expect("mock 收到了请求");
        assert!(
            auth.is_none(),
            "本地 profile 不应发送 Authorization: {auth:?}"
        );
        assert_eq!(body["model"], "override-model");
        assert_eq!(body["stream"], true);
        assert_eq!(body["num_ctx"], 32768);
        assert_eq!(body["temperature"], 0.5);
        assert_eq!(body["max_tokens"], 256);
        assert_eq!(
            body["reasoning_effort"], "high",
            "思考链强度应映射到 OpenAI 兼容端点的 reasoning_effort"
        );
        assert_eq!(body["tools"][0]["function"]["name"], "ls");
        assert_eq!(body["messages"][0]["role"], "system");
    }

    #[tokio::test]
    async fn api_key_is_sent_as_bearer_when_present() {
        let seen: Arc<std::sync::Mutex<Option<String>>> = Arc::default();
        let captured = seen.clone();
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move |headers: axum::http::HeaderMap| {
                let captured = captured.clone();
                async move {
                    *captured.lock().unwrap() = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_string);
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        "data: [DONE]\n\n",
                    )
                        .into_response()
                }
            }),
        );
        let base = start_mock(router).await;
        let provider = OpenAiProvider::new(&profile_for(&base), Some("sk-test".into())).unwrap();
        let stream = provider
            .stream(ChatRequest {
                messages: vec![ChatMessage::user("hi")],
                ..ChatRequest::default()
            })
            .await
            .unwrap();
        let _ = collect(stream).await;
        assert_eq!(seen.lock().unwrap().as_deref(), Some("Bearer sk-test"));
    }

    #[tokio::test]
    async fn retries_transient_failures_then_succeeds() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let counter = counter.clone();
                async move {
                    let attempt = counter.fetch_add(1, Ordering::SeqCst);
                    if attempt < 2 {
                        (axum::http::StatusCode::BAD_GATEWAY, "upstream down").into_response()
                    } else {
                        (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            "data: {\"choices\":[{\"delta\":{\"content\":\"recovered\"}}]}\n\ndata: [DONE]\n\n",
                        )
                            .into_response()
                    }
                }
            }),
        );
        let base = start_mock(router).await;
        let provider = OpenAiProvider::new(&profile_for(&base), None)
            .unwrap()
            .with_backoff_base(Duration::from_millis(5));

        let stream = provider
            .stream(ChatRequest {
                messages: vec![ChatMessage::user("hi")],
                ..ChatRequest::default()
            })
            .await
            .expect("第三次应成功");
        let (events, error) = collect(stream).await;
        assert!(error.is_none(), "{error:?}");
        assert!(events.contains(&AssistantEvent::TextDelta("recovered".into())));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn gives_up_after_max_retries_and_reports_transient() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    (axum::http::StatusCode::SERVICE_UNAVAILABLE, "down").into_response()
                }
            }),
        );
        let base = start_mock(router).await;
        let provider = OpenAiProvider::new(&profile_for(&base), None)
            .unwrap()
            .with_backoff_base(Duration::from_millis(5))
            .with_max_retries(2);

        let error = provider
            .stream(ChatRequest {
                messages: vec![ChatMessage::user("hi")],
                ..ChatRequest::default()
            })
            .await
            .err()
            .expect("应重试后失败");
        assert!(matches!(error, LlmError::Transient(_)), "{error:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 3, "1 次初始 + 2 次重试");
    }

    #[tokio::test]
    async fn context_overflow_is_classified_and_not_retried() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        r#"{"error":{"code":"context_length_exceeded","message":"maximum context length is 32768 tokens"}}"#,
                    )
                        .into_response()
                }
            }),
        );
        let base = start_mock(router).await;
        let provider = OpenAiProvider::new(&profile_for(&base), None)
            .unwrap()
            .with_backoff_base(Duration::from_millis(5));

        let error = provider
            .stream(ChatRequest {
                messages: vec![ChatMessage::user("hi")],
                ..ChatRequest::default()
            })
            .await
            .err()
            .expect("应判上下文超限");
        assert!(matches!(error, LlmError::ContextOverflow(_)), "{error:?}");
        assert_eq!(error.code(), wc_core::ErrorCode::ContextOverflow);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "上下文超限不重试");
    }

    #[tokio::test]
    async fn rate_limit_honours_retry_after_header() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let counter = counter.clone();
                async move {
                    let attempt = counter.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        (
                            axum::http::StatusCode::TOO_MANY_REQUESTS,
                            [(axum::http::header::RETRY_AFTER, "1")],
                            "slow down",
                        )
                            .into_response()
                    } else {
                        (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            "data: [DONE]\n\n",
                        )
                            .into_response()
                    }
                }
            }),
        );
        let base = start_mock(router).await;
        let provider = OpenAiProvider::new(&profile_for(&base), None).unwrap();
        let started = std::time::Instant::now();
        let stream = provider
            .stream(ChatRequest {
                messages: vec![ChatMessage::user("hi")],
                ..ChatRequest::default()
            })
            .await
            .expect("限流后重试成功");
        let _ = collect(stream).await;
        assert!(
            started.elapsed() >= Duration::from_millis(900),
            "应等待 Retry-After: 1s，实际 {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn malformed_sse_frame_surfaces_bad_stream() {
        let body = "data: {not json}\n\n";
        let base = start_mock(sse_handler(body)).await;
        let provider = OpenAiProvider::new(&profile_for(&base), None).unwrap();
        let stream = provider
            .stream(ChatRequest {
                messages: vec![ChatMessage::user("hi")],
                ..ChatRequest::default()
            })
            .await
            .unwrap();
        let (_, error) = collect(stream).await;
        let error = error.expect("应报流解析失败");
        assert!(matches!(error, LlmError::BadStream(_)), "{error:?}");
        assert_eq!(error.code(), wc_core::ErrorCode::ProviderBadStream);
    }

    #[tokio::test]
    async fn error_object_inside_200_stream_is_detected() {
        let body = "data: {\"error\":{\"message\":\"prompt is too long\"}}\n\n";
        let base = start_mock(sse_handler(body)).await;
        let provider = OpenAiProvider::new(&profile_for(&base), None).unwrap();
        let stream = provider
            .stream(ChatRequest {
                messages: vec![ChatMessage::user("hi")],
                ..ChatRequest::default()
            })
            .await
            .unwrap();
        let (_, error) = collect(stream).await;
        assert!(
            matches!(error, Some(LlmError::ContextOverflow(_))),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn unreachable_endpoint_reports_transient_error() {
        let profile = profile_for("http://127.0.0.1:1/v1");
        let provider = OpenAiProvider::new(&profile, None)
            .unwrap()
            .with_backoff_base(Duration::from_millis(5))
            .with_max_retries(1);
        let error = provider
            .stream(ChatRequest {
                messages: vec![ChatMessage::user("hi")],
                ..ChatRequest::default()
            })
            .await
            .err()
            .expect("连不上应报错");
        assert!(matches!(error, LlmError::Transient(_)), "{error:?}");
    }

    #[tokio::test]
    async fn concurrency_limit_serialises_requests() {
        let profile = profile_for("http://127.0.0.1:1/v1");
        let mut profile = profile;
        profile.concurrency = Some(1);
        let provider = Arc::new(OpenAiProvider::new(&profile, None).unwrap());
        assert_eq!(provider.available_permits(), 1);
        assert_eq!(profile.effective_concurrency(), 1);
    }

    #[tokio::test]
    async fn non_openai_protocol_is_rejected_in_m1() {
        let mut profile = profile_for("https://api.anthropic.com");
        profile.protocol = Protocol::Anthropic;
        let error = OpenAiProvider::new(&profile, None)
            .err()
            .expect("M1 只实现 openai 协议");
        assert!(matches!(error, LlmError::Config(_)), "{error:?}");
    }

    #[test]
    fn endpoint_url_building_is_idempotent() {
        assert_eq!(
            chat_completions_url("http://127.0.0.1:8080/v1/"),
            "http://127.0.0.1:8080/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("http://127.0.0.1:8080/v1/chat/completions"),
            "http://127.0.0.1:8080/v1/chat/completions"
        );
    }

    #[test]
    fn usage_parsing_supports_deepseek_cache_field() {
        let usage = parse_usage(&json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "prompt_cache_hit_tokens": 60
        }));
        assert_eq!(usage.input, 40, "input 只记未命中缓存的输入");
        assert_eq!(usage.output, 20);
        assert_eq!(usage.cache_read, 60);
        assert_eq!(usage.cache_creation, 0);

        let with_write = parse_usage(&json!({
            "prompt_tokens": 100,
            "completion_tokens": 10,
            "prompt_tokens_details": { "cached_tokens": 30, "cache_creation_tokens": 20 }
        }));
        assert_eq!(with_write.input, 50);
        assert_eq!(with_write.cache_read, 30);
        assert_eq!(with_write.cache_creation, 20);
    }
}
