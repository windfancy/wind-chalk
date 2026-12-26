//! AWS Bedrock Provider（Converse 流式 API）。
//!
//! 两处与其它协议不同：
//! 1. 认证：这里用 **Bedrock API key**（`Authorization: Bearer <key>`）。SigV4 签名留待后续
//!    （等真正需要 IAM 凭证链时再加，避免在没有凭据的环境里写不可测的签名代码）。
//! 2. 流格式：AWS event-stream 二进制帧（不是 SSE）。帧解析见 [`eventstream_parser`]。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use wc_core::profile::{ModelProfile, Protocol};

use crate::error::LlmError;
use crate::http::{HttpPolicy, build_client, byte_stream, send_with_retry};
use crate::sse::{FrameParser, framed_stream};
use crate::types::{
    AssistantEvent, ChatMessage, ChatRequest, Provider, ProviderStream, Role, ToolSpec, Usage,
};

/// Bedrock Provider。
pub struct BedrockProvider {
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

impl BedrockProvider {
    /// 按 profile 构造。
    pub fn new(profile: &ModelProfile, api_key: Option<String>) -> Result<Self, LlmError> {
        if profile.protocol != Protocol::Bedrock {
            return Err(LlmError::Config(format!(
                "BedrockProvider 收到协议 {}",
                profile.protocol
            )));
        }
        let timeouts = profile.effective_timeouts();
        Ok(Self {
            client: build_client(&timeouts)?,
            endpoint: converse_stream_url(&profile.base_url, &profile.model),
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
        let system: Vec<Value> = request
            .messages
            .iter()
            .filter(|message| message.role == Role::System)
            .map(|message| json!({ "text": message.content }))
            .collect();

        let mut messages: Vec<Value> = Vec::new();
        for message in &request.messages {
            let (role, blocks) = converse_message(message);
            if role.is_empty() || blocks.is_empty() {
                continue;
            }
            match messages.last_mut() {
                Some(last) if last["role"] == json!(role) => {
                    if let Some(array) = last["content"].as_array_mut() {
                        array.extend(blocks);
                    }
                }
                _ => messages.push(json!({ "role": role, "content": blocks })),
            }
        }

        let mut inference = serde_json::Map::new();
        let max_tokens = request.max_output.or(self.max_output).unwrap_or(4096);
        inference.insert("maxTokens".into(), json!(max_tokens));
        if let Some(temperature) = request.temperature.or(self.temperature) {
            inference.insert("temperature".into(), json!(temperature));
        }

        let mut body = json!({
            "messages": messages,
            "inferenceConfig": Value::Object(inference),
        });
        if !system.is_empty() {
            body["system"] = Value::Array(system);
        }
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request.tools.iter().map(tool_to_json).collect();
            body["toolConfig"] = json!({ "tools": tools });
        }
        if let Some(extra) = self.params.as_object() {
            for (key, value) in extra {
                if !matches!(key.as_str(), "messages" | "system" | "toolConfig") {
                    body[key] = value.clone();
                }
            }
        }
        body
    }
}

fn tool_to_json(tool: &ToolSpec) -> Value {
    json!({
        "toolSpec": {
            "name": tool.name,
            "description": tool.description,
            "inputSchema": { "json": tool.parameters },
        }
    })
}

fn converse_message(message: &ChatMessage) -> (&'static str, Vec<Value>) {
    match message.role {
        Role::System => ("", Vec::new()),
        Role::User => ("user", vec![json!({ "text": message.content })]),
        Role::Assistant => {
            let mut blocks = Vec::new();
            if !message.content.trim().is_empty() {
                blocks.push(json!({ "text": message.content }));
            }
            for call in &message.tool_calls {
                let input: Value = serde_json::from_str(&call.arguments)
                    .unwrap_or_else(|_| json!({ "raw": call.arguments }));
                blocks.push(json!({
                    "toolUse": {
                        "toolUseId": call.id,
                        "name": call.name,
                        "input": input,
                    }
                }));
            }
            ("assistant", blocks)
        }
        Role::Tool => (
            "user",
            vec![json!({
                "toolResult": {
                    "toolUseId": message.tool_call_id.clone().unwrap_or_default(),
                    "content": [{ "text": message.content }],
                }
            })],
        ),
    }
}

/// `base_url` + model → `converse-stream` 端点。
pub fn converse_stream_url(base_url: &str, model: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.contains("/converse-stream") {
        return base.to_string();
    }
    format!("{base}/model/{model}/converse-stream")
}

#[async_trait]
impl Provider for BedrockProvider {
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
                .header("content-type", "application/json")
                .header("accept", "application/vnd.amazon.eventstream")
                .json(&body);
            if let Some(key) = &self.api_key {
                builder = builder.header("authorization", format!("Bearer {key}"));
            }
            builder
        })
        .await?;

        Ok(framed_stream(
            byte_stream(response),
            Duration::from_secs(self.policy.timeouts.total_s),
            Some(permit),
            eventstream_parser(),
        ))
    }

    fn model(&self) -> &str {
        &self.model
    }
}

/// AWS event-stream 帧解析器（不做 CRC 校验：CRC 只影响完整性告警，不影响解析）。
pub fn eventstream_parser() -> FrameParser {
    let mut buffer: Vec<u8> = Vec::new();
    Box::new(
        move |chunk: &[u8], pending: &mut VecDeque<Result<AssistantEvent, LlmError>>| {
            buffer.extend_from_slice(chunk);
            while let Some(frame) = take_frame(&mut buffer) {
                match parse_bedrock_frame(&frame) {
                    Ok(events) => {
                        for event in events {
                            pending.push_back(Ok(event));
                        }
                    }
                    Err(error) => pending.push_back(Err(error)),
                }
            }
        },
    )
}

/// 一帧解出来的部分。
struct Frame {
    event_type: String,
    payload: Vec<u8>,
}

fn take_frame(buffer: &mut Vec<u8>) -> Option<Frame> {
    if buffer.len() < 12 {
        return None;
    }
    let total_len = u32::from_be_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
    let headers_len = u32::from_be_bytes([buffer[4], buffer[5], buffer[6], buffer[7]]) as usize;
    if total_len < 16 || buffer.len() < total_len {
        return None;
    }
    let frame: Vec<u8> = buffer.drain(..total_len).collect();
    let headers = &frame[12..12 + headers_len.min(frame.len() - 12)];
    let payload_start = 12 + headers_len;
    let payload_end = frame.len().saturating_sub(4);
    let payload = if payload_start <= payload_end {
        frame[payload_start..payload_end].to_vec()
    } else {
        Vec::new()
    };
    let event_type = header_value(headers, ":event-type").unwrap_or_default();
    Some(Frame {
        event_type,
        payload,
    })
}

/// 在 headers 区里找某个字符串头。
fn header_value(headers: &[u8], wanted: &str) -> Option<String> {
    let mut cursor = 0usize;
    while cursor < headers.len() {
        let name_len = headers[cursor] as usize;
        cursor += 1;
        if cursor + name_len > headers.len() {
            return None;
        }
        let name = String::from_utf8_lossy(&headers[cursor..cursor + name_len]).to_string();
        cursor += name_len;
        if cursor >= headers.len() {
            return None;
        }
        let value_type = headers[cursor];
        cursor += 1;
        match value_type {
            0 | 1 => {} // true / false：无值
            2 => cursor += 1,
            3 => cursor += 2,
            4 => cursor += 4,
            5 => cursor += 8,
            6 => {
                if cursor + 2 > headers.len() {
                    return None;
                }
                let len = u16::from_be_bytes([headers[cursor], headers[cursor + 1]]) as usize;
                cursor += 2 + len;
            }
            7 => {
                if cursor + 2 > headers.len() {
                    return None;
                }
                let len = u16::from_be_bytes([headers[cursor], headers[cursor + 1]]) as usize;
                cursor += 2;
                if cursor + len > headers.len() {
                    return None;
                }
                let value = String::from_utf8_lossy(&headers[cursor..cursor + len]).to_string();
                cursor += len;
                if name == wanted {
                    return Some(value);
                }
            }
            _ => return None,
        }
        if cursor > headers.len() {
            return None;
        }
    }
    None
}

fn parse_bedrock_frame(frame: &Frame) -> Result<Vec<AssistantEvent>, LlmError> {
    if frame.payload.is_empty() {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_slice(&frame.payload)
        .map_err(|error| LlmError::BadStream(format!("Bedrock 帧不是 JSON: {error}")))?;
    let mut events = Vec::new();
    match frame.event_type.as_str() {
        "contentBlockStart" => {
            let index = value
                .get("contentBlockIndex")
                .and_then(|value| value.as_u64())
                .unwrap_or(0) as usize;
            if let Some(tool) = value.pointer("/start/toolUse") {
                events.push(AssistantEvent::ToolCallDelta {
                    index,
                    id: tool
                        .get("toolUseId")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                    name: tool
                        .get("name")
                        .and_then(|value| value.as_str())
                        .map(str::to_string),
                    arguments_delta: String::new(),
                });
            }
        }
        "contentBlockDelta" => {
            let index = value
                .get("contentBlockIndex")
                .and_then(|value| value.as_u64())
                .unwrap_or(0) as usize;
            if let Some(text) = value
                .pointer("/delta/text")
                .and_then(|value| value.as_str())
                && !text.is_empty()
            {
                events.push(AssistantEvent::TextDelta(text.to_string()));
            }
            if let Some(text) = value
                .pointer("/delta/reasoningContent/text")
                .and_then(|value| value.as_str())
                && !text.is_empty()
            {
                events.push(AssistantEvent::ThinkingDelta(text.to_string()));
            }
            if let Some(partial) = value
                .pointer("/delta/toolUse/input")
                .and_then(|value| value.as_str())
                && !partial.is_empty()
            {
                events.push(AssistantEvent::ToolCallDelta {
                    index,
                    id: None,
                    name: None,
                    arguments_delta: partial.to_string(),
                });
            }
        }
        "messageStop" => {
            events.push(AssistantEvent::Finish {
                reason: value
                    .get("stopReason")
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
            });
        }
        "metadata" => {
            if let Some(usage) = value.get("usage") {
                events.push(AssistantEvent::Usage(Usage {
                    input: usage
                        .get("inputTokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0),
                    output: usage
                        .get("outputTokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0),
                    cache_read: usage
                        .get("cacheReadInputTokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0),
                    cache_creation: usage
                        .get("cacheWriteInputTokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0),
                }));
            }
        }
        "throttlingException" | "modelStreamErrorException" | "internalServerException" => {
            let message = value
                .get("message")
                .and_then(|value| value.as_str())
                .unwrap_or(&frame.event_type)
                .to_string();
            return Err(match frame.event_type.as_str() {
                "throttlingException" => LlmError::RateLimited {
                    message,
                    retry_after_s: None,
                },
                _ => LlmError::Transient(message),
            });
        }
        _ => {}
    }
    Ok(events)
}

/// 测试/诊断用：把一帧编成 AWS event-stream 字节（只编字符串头）。
pub fn encode_frame(event_type: &str, payload: &[u8]) -> Vec<u8> {
    let mut headers = Vec::new();
    headers.push(11u8);
    headers.extend_from_slice(b":event-type");
    headers.push(7u8);
    headers.extend_from_slice(&(event_type.len() as u16).to_be_bytes());
    headers.extend_from_slice(event_type.as_bytes());

    let total_len = 12 + headers.len() + payload.len() + 4;
    let mut frame = Vec::with_capacity(total_len);
    frame.extend_from_slice(&(total_len as u32).to_be_bytes());
    frame.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    frame.extend_from_slice(&0u32.to_be_bytes()); // prelude crc（不校验）
    frame.extend_from_slice(&headers);
    frame.extend_from_slice(payload);
    frame.extend_from_slice(&0u32.to_be_bytes()); // message crc（不校验）
    frame
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ToolCall;
    use futures_util::StreamExt;
    use futures_util::stream;
    use wc_core::profile::{CacheMode, Caps, Timeouts};

    fn profile() -> ModelProfile {
        ModelProfile {
            id: 4,
            name: "bedrock".into(),
            protocol: Protocol::Bedrock,
            preset: None,
            base_url: "https://bedrock-runtime.us-east-1.amazonaws.com".into(),
            model: "anthropic.claude-test".into(),
            api_key_env: None,
            has_key: true,
            context_window: Some(200_000),
            model_max_context: Some(200_000),
            max_output: Some(1024),
            temperature: Some(0.2),
            thinking: None,
            params: serde_json::json!({}),
            timeouts: Some(Timeouts::default()),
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
    fn endpoint_building() {
        assert_eq!(
            converse_stream_url("https://bedrock-runtime.us-east-1.amazonaws.com", "m1"),
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/m1/converse-stream"
        );
        assert_eq!(
            converse_stream_url("https://host/model/m1/converse-stream", "m1"),
            "https://host/model/m1/converse-stream"
        );
    }

    #[test]
    fn body_uses_tool_spec_and_tool_result_blocks() {
        let provider = BedrockProvider::new(&profile(), None).unwrap();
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
                ChatMessage::tool_result("call_1", "a.txt"),
            ],
            tools: vec![ToolSpec {
                name: "ls".into(),
                description: "list".into(),
                parameters: json!({"type":"object","properties":{}}),
            }],
            temperature: None,
            max_output: None,
            thinking: None,
        };
        let body = provider.build_body(&request);
        assert_eq!(body["system"][0]["text"], "be brief");
        assert_eq!(body["messages"][0]["content"][0]["text"], "hi");
        assert_eq!(
            body["messages"][1]["content"][0]["toolUse"]["toolUseId"],
            "call_1"
        );
        assert_eq!(
            body["messages"][1]["content"][0]["toolUse"]["input"]["path"],
            "."
        );
        assert_eq!(
            body["messages"][2]["content"][0]["toolResult"]["toolUseId"],
            "call_1"
        );
        assert_eq!(body["toolConfig"]["tools"][0]["toolSpec"]["name"], "ls");
        assert_eq!(
            body["toolConfig"]["tools"][0]["toolSpec"]["inputSchema"]["json"]["type"],
            "object"
        );
        assert_eq!(body["inferenceConfig"]["maxTokens"], 1024);
    }

    #[test]
    fn frame_decoding_handles_headers_and_payloads() {
        let mut parser = eventstream_parser();
        let mut pending = VecDeque::new();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&encode_frame(
            "contentBlockDelta",
            br#"{"contentBlockIndex":0,"delta":{"text":"Hello"}}"#,
        ));
        bytes.extend_from_slice(&encode_frame(
            "contentBlockDelta",
            br#"{"contentBlockIndex":0,"delta":{"reasoningContent":{"text":"hmm"}}}"#,
        ));
        bytes.extend_from_slice(&encode_frame(
            "contentBlockStart",
            br#"{"contentBlockIndex":1,"start":{"toolUse":{"toolUseId":"toolu_1","name":"ls"}}}"#,
        ));
        bytes.extend_from_slice(&encode_frame(
            "contentBlockDelta",
            br#"{"contentBlockIndex":1,"delta":{"toolUse":{"input":"{\"path\":\".\"}"}}}"#,
        ));
        bytes.extend_from_slice(&encode_frame(
            "messageStop",
            br#"{"stopReason":"tool_use"}"#,
        ));
        bytes.extend_from_slice(&encode_frame(
            "metadata",
            br#"{"usage":{"inputTokens":30,"outputTokens":7,"cacheReadInputTokens":4}}"#,
        ));

        // 故意在中间切断，验证半帧缓冲。
        let (head, tail) = bytes.split_at(10);
        parser(head, &mut pending);
        assert!(pending.is_empty(), "半帧不该产出事件");
        parser(tail, &mut pending);

        let events: Vec<AssistantEvent> = pending
            .into_iter()
            .map(|item| item.expect("event"))
            .collect();
        assert!(events.contains(&AssistantEvent::TextDelta("Hello".into())));
        assert!(events.contains(&AssistantEvent::ThinkingDelta("hmm".into())));
        assert!(events.contains(&AssistantEvent::Finish {
            reason: Some("tool_use".into())
        }));
        assert!(events.iter().any(|event| matches!(
            event,
            AssistantEvent::Usage(Usage {
                input: 30,
                output: 7,
                cache_read: 4,
                cache_creation: 0
            })
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AssistantEvent::ToolCallDelta {
                index: 1,
                id: Some(id),
                name: Some(name),
                ..
            } if id == "toolu_1" && name == "ls"
        )));
    }

    #[test]
    fn throttling_frame_becomes_rate_limited() {
        let mut parser = eventstream_parser();
        let mut pending = VecDeque::new();
        parser(
            &encode_frame("throttlingException", br#"{"message":"too many requests"}"#),
            &mut pending,
        );
        let item = pending.pop_front().unwrap();
        assert!(
            matches!(item, Err(LlmError::RateLimited { .. })),
            "{item:?}"
        );
    }

    #[tokio::test]
    async fn stream_end_to_end_over_binary_frames() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&encode_frame(
            "contentBlockDelta",
            br#"{"contentBlockIndex":0,"delta":{"text":"hi from bedrock"}}"#,
        ));
        bytes.extend_from_slice(&encode_frame(
            "messageStop",
            br#"{"stopReason":"end_turn"}"#,
        ));
        let inner: crate::sse::ByteStream = Box::pin(stream::iter(vec![Ok(bytes)]));
        let mut events = framed_stream(inner, Duration::from_secs(5), None, eventstream_parser());
        let mut collected = Vec::new();
        while let Some(item) = events.next().await {
            collected.push(item.unwrap());
        }
        assert!(
            collected.contains(&AssistantEvent::TextDelta("hi from bedrock".into())),
            "{collected:?}"
        );
        assert!(collected.iter().any(|event| matches!(
            event,
            AssistantEvent::Finish { reason: Some(reason) } if reason == "end_turn"
        )));
    }
}
