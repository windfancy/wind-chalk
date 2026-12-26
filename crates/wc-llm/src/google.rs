//! Google Gemini Provider（`generateContent` 流式，`?alt=sse`）。
//!
//! 差异：角色只有 user/model；工具结果走 `functionResponse`（需要工具名）；用量在
//! `usageMetadata`；`thought: true` 的 part 是思考内容。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use wc_core::profile::{ModelProfile, Protocol};

use crate::error::LlmError;
use crate::http::{HttpPolicy, build_client, byte_stream, send_with_retry};
use crate::sse::{framed_stream, sse_parser};
use crate::types::{AssistantEvent, ChatRequest, Provider, ProviderStream, Role, ToolSpec, Usage};

/// Gemini Provider。
pub struct GoogleProvider {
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

impl GoogleProvider {
    /// 按 profile 构造。
    pub fn new(profile: &ModelProfile, api_key: Option<String>) -> Result<Self, LlmError> {
        if profile.protocol != Protocol::Google {
            return Err(LlmError::Config(format!(
                "GoogleProvider 收到协议 {}",
                profile.protocol
            )));
        }
        let timeouts = profile.effective_timeouts();
        Ok(Self {
            client: build_client(&timeouts)?,
            endpoint: stream_url(&profile.base_url, &profile.model),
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
        let mut system_parts: Vec<Value> = Vec::new();
        let mut contents: Vec<Value> = Vec::new();

        for message in &request.messages {
            match message.role {
                Role::System => system_parts.push(json!({ "text": message.content })),
                Role::User => push_part(&mut contents, "user", json!({ "text": message.content })),
                Role::Assistant => {
                    if !message.content.trim().is_empty() {
                        push_part(&mut contents, "model", json!({ "text": message.content }));
                    }
                    for call in &message.tool_calls {
                        let args: Value = serde_json::from_str(&call.arguments)
                            .unwrap_or_else(|_| json!({ "raw": call.arguments }));
                        push_part(
                            &mut contents,
                            "model",
                            json!({ "functionCall": { "name": call.name, "args": args } }),
                        );
                    }
                }
                Role::Tool => {
                    let name = message
                        .tool_name
                        .clone()
                        .or_else(|| message.tool_call_id.clone())
                        .unwrap_or_else(|| "tool".to_string());
                    push_part(
                        &mut contents,
                        "user",
                        json!({
                            "functionResponse": {
                                "name": name,
                                "response": { "result": message.content }
                            }
                        }),
                    );
                }
            }
        }

        let mut body = json!({ "contents": contents });
        if !system_parts.is_empty() {
            body["systemInstruction"] = json!({ "parts": system_parts });
        }
        if !request.tools.is_empty() {
            let declarations: Vec<Value> = request.tools.iter().map(tool_to_json).collect();
            body["tools"] = json!([{ "functionDeclarations": declarations }]);
            body["toolConfig"] = json!({ "functionCallingConfig": { "mode": "AUTO" } });
        }
        let mut generation = serde_json::Map::new();
        if let Some(temperature) = request.temperature.or(self.temperature) {
            generation.insert("temperature".into(), json!(temperature));
        }
        if let Some(max_output) = request.max_output.or(self.max_output) {
            generation.insert("maxOutputTokens".into(), json!(max_output));
        }
        if let Some(thinking) = request.thinking.as_deref() {
            generation.insert(
                "thinkingConfig".into(),
                json!({ "thinkingBudget": thinking_budget(thinking) }),
            );
        }
        if !generation.is_empty() {
            body["generationConfig"] = Value::Object(generation);
        }
        if let Some(extra) = self.params.as_object() {
            for (key, value) in extra {
                if !matches!(key.as_str(), "contents" | "tools" | "systemInstruction") {
                    body[key] = value.clone();
                }
            }
        }
        body
    }
}

fn push_part(contents: &mut Vec<Value>, role: &str, part: Value) {
    // 相邻同角色合并 parts（Gemini 要求 functionResponse 紧跟在 functionCall 之后的 user 轮次里）。
    if let Some(last) = contents.last_mut()
        && last["role"] == json!(role)
        && let Some(parts) = last["parts"].as_array_mut()
    {
        parts.push(part);
        return;
    }
    contents.push(json!({ "role": role, "parts": [part] }));
}

fn thinking_budget(level: &str) -> i64 {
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
        "parameters": tool.parameters,
    })
}

/// `base_url` + model → `streamGenerateContent?alt=sse` 端点。
pub fn stream_url(base_url: &str, model: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let base = base.strip_suffix("/v1beta").unwrap_or(base);
    format!("{base}/v1beta/models/{model}:streamGenerateContent?alt=sse")
}

#[async_trait]
impl Provider for GoogleProvider {
    async fn stream(&self, request: ChatRequest) -> Result<ProviderStream, LlmError> {
        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| LlmError::Cancelled)?;
        let body = self.build_body(&request);

        let response = send_with_retry(&self.policy, || {
            let mut builder = self.client.post(&self.endpoint).json(&body);
            if let Some(key) = &self.api_key {
                builder = builder.header("x-goog-api-key", key);
            }
            builder
        })
        .await?;

        // 跨帧全局工具序号：Gemini 每帧的 parts 从 0 重新开始编号，且 functionCall 通常无 id，
        // 若不跨帧递增序号，第二帧起的并行工具会全部落到 index 0 被合并坏。
        let mut next_tool_index = 0usize;
        let parser = sse_parser(Box::new(move |value: &Value| {
            let mut events = parse_google(value)?;
            for event in &mut events {
                if let AssistantEvent::ToolCallDelta { index, .. } = event {
                    *index = next_tool_index;
                    next_tool_index += 1;
                }
            }
            Ok(events)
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

fn parse_google(value: &Value) -> Result<Vec<AssistantEvent>, LlmError> {
    let mut events = Vec::new();

    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string();
        return Err(crate::error::classify_status(400, &message, None));
    }

    if let Some(usage) = value.get("usageMetadata") {
        let cache_read = usage
            .get("cachedContentTokenCount")
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        let prompt = usage
            .get("promptTokenCount")
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        events.push(AssistantEvent::Usage(Usage {
            input: prompt.saturating_sub(cache_read),
            output: usage
                .get("candidatesTokenCount")
                .and_then(|value| value.as_u64())
                .unwrap_or(0),
            cache_read,
            cache_creation: 0,
        }));
    }

    let Some(candidate) = value.get("candidates").and_then(|value| value.get(0)) else {
        return Ok(events);
    };

    if let Some(parts) = candidate
        .pointer("/content/parts")
        .and_then(|value| value.as_array())
    {
        let mut tool_index = 0usize;
        for part in parts {
            if let Some(text) = part.get("text").and_then(|value| value.as_str()) {
                if part.get("thought").and_then(|value| value.as_bool()) == Some(true) {
                    if !text.is_empty() {
                        events.push(AssistantEvent::ThinkingDelta(text.to_string()));
                    }
                } else if !text.is_empty() {
                    events.push(AssistantEvent::TextDelta(text.to_string()));
                }
            }
            if let Some(call) = part.get("functionCall") {
                let name = call
                    .get("name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_string();
                let arguments = call
                    .get("args")
                    .map(|args| args.to_string())
                    .unwrap_or_else(|| "{}".to_string());
                events.push(AssistantEvent::ToolCallDelta {
                    index: tool_index,
                    id: call
                        .get("id")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                    name: Some(name),
                    arguments_delta: arguments,
                });
                tool_index += 1;
            }
        }
    }

    if let Some(reason) = candidate
        .get("finishReason")
        .and_then(|value| value.as_str())
    {
        events.push(AssistantEvent::Finish {
            reason: Some(reason.to_string()),
        });
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ChatMessage;
    use crate::types::ToolCall;
    use axum::Router;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use futures_util::StreamExt;
    use wc_core::profile::{CacheMode, Caps, Timeouts};

    fn profile(base_url: &str) -> ModelProfile {
        ModelProfile {
            id: 3,
            name: "gemini".into(),
            protocol: Protocol::Google,
            preset: None,
            base_url: base_url.to_string(),
            model: "gemini-test".into(),
            api_key_env: None,
            has_key: true,
            context_window: Some(1_000_000),
            model_max_context: Some(1_000_000),
            max_output: Some(2048),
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

    #[test]
    fn endpoint_building_handles_v1beta_suffix() {
        assert_eq!(
            stream_url(
                "https://generativelanguage.googleapis.com",
                "gemini-2.5-pro"
            ),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            stream_url("https://generativelanguage.googleapis.com/v1beta/", "m"),
            "https://generativelanguage.googleapis.com/v1beta/models/m:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn body_uses_parts_and_function_response() {
        let provider =
            GoogleProvider::new(&profile("https://generativelanguage.googleapis.com"), None)
                .unwrap();
        let request = ChatRequest {
            model: String::new(),
            messages: vec![
                ChatMessage::system("be brief"),
                ChatMessage::user("hi"),
                ChatMessage::assistant_with_tools(
                    "",
                    vec![ToolCall {
                        id: "call_1".into(),
                        name: "ls".into(),
                        arguments: "{\"path\":\".\"}".into(),
                    }],
                ),
                ChatMessage::tool_result_named("call_1", "ls", "a.txt"),
            ],
            tools: vec![ToolSpec {
                name: "ls".into(),
                description: "list".into(),
                parameters: json!({"type":"object","properties":{}}),
            }],
            temperature: None,
            max_output: None,
            thinking: Some("low".into()),
        };
        let body = provider.build_body(&request);
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "be brief");
        assert_eq!(body["contents"][0]["role"], "user");
        assert_eq!(body["contents"][0]["parts"][0]["text"], "hi");
        // assistant 的 functionCall
        assert_eq!(body["contents"][1]["role"], "model");
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["name"],
            "ls"
        );
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["args"]["path"],
            "."
        );
        // tool 结果合并到同一条 user 轮次（前一条 user 是 "hi"，所以这里是新的一条）
        assert_eq!(body["contents"][2]["role"], "user");
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            "ls"
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["response"]["result"],
            "a.txt"
        );
        assert_eq!(body["tools"][0]["functionDeclarations"][0]["name"], "ls");
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            2048
        );
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 2048);
    }

    #[tokio::test]
    async fn streams_text_function_call_and_usage() {
        let body = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Hi \"},{\"text\":\"hmm\",\"thought\":true}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"ls\",\"args\":{\"path\":\".\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":13,\"candidatesTokenCount\":4,\"cachedContentTokenCount\":2}}\n\n",
        );
        let app = Router::new().route(
            "/v1beta/models/gemini-test:streamGenerateContent",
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

        let provider =
            GoogleProvider::new(&profile(&format!("http://{addr}")), Some("k".into())).unwrap();
        let mut stream = provider
            .stream(ChatRequest {
                messages: vec![ChatMessage::user("hi")],
                ..ChatRequest::default()
            })
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.unwrap());
        }
        assert!(events.contains(&AssistantEvent::TextDelta("Hi ".into())));
        assert!(events.contains(&AssistantEvent::ThinkingDelta("hmm".into())));
        assert!(events.iter().any(|event| matches!(
            event,
            AssistantEvent::Usage(Usage {
                input: 11,
                output: 4,
                cache_read: 2,
                cache_creation: 0
            })
        )));
        assert!(events.contains(&AssistantEvent::Finish {
            reason: Some("STOP".into())
        }));
        assert!(events.iter().any(|event| matches!(
            event,
            AssistantEvent::ToolCallDelta {
                index: 0,
                name: Some(name),
                arguments_delta,
                ..
            } if name == "ls" && arguments_delta.contains("path")
        )));
    }
}
