//! Provider 层的消息 / 事件 / 请求类型（与具体协议无关）。

use std::pin::Pin;

use async_trait::async_trait;
use futures_util::Stream;
use serde::{Deserialize, Serialize};

use crate::error::LlmError;

/// 对话角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "system" => Some(Self::System),
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "tool" => Some(Self::Tool),
            _ => None,
        }
    }
}

/// 一次工具调用（`arguments` 保留 JSON 原文，由执行层负责校验）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// 一条对话消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// 工具结果消息对应的工具名（某些协议要求回传名称而非 id）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

impl ChatMessage {
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: text.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: text.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: text.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn assistant_with_tools(text: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: text.into(),
            tool_calls,
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: None,
        }
    }

    /// 带工具名的工具结果（Gemini 的 `functionResponse` 需要）。
    pub fn tool_result_named(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: Some(tool_name.into()),
        }
    }
}

/// 工具规格（送给模型的 JSON Schema）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// 用量。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub cache_read: u64,
}

impl Usage {
    pub fn total(&self) -> u64 {
        self.input + self.output
    }
}

/// 一次模型请求。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
    pub temperature: Option<f64>,
    pub max_output: Option<u32>,
    /// 思考强度（`low` / `medium` / `high`）；由各协议映射成自己的字段。
    pub thinking: Option<String>,
}

/// 流式事件。
#[derive(Debug, Clone, PartialEq)]
pub enum AssistantEvent {
    /// 正文增量。
    TextDelta(String),
    /// 思考增量（reasoning / thinking）。
    ThinkingDelta(String),
    /// 工具调用增量：按 `index` 累积。
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: String,
    },
    /// 用量（通常在最后一帧）。
    Usage(Usage),
    /// 结束（`reason` = 原始 finish_reason）。
    Finish { reason: Option<String> },
}

/// 事件流。
pub type ProviderStream = Pin<Box<dyn Stream<Item = Result<AssistantEvent, LlmError>> + Send>>;

/// 模型 Provider。
#[async_trait]
pub trait Provider: Send + Sync {
    /// 发起一次流式请求。返回的流可能先产出若干事件再报错。
    async fn stream(&self, request: ChatRequest) -> Result<ProviderStream, LlmError>;

    /// 该 provider 绑定的模型名（诊断/用量记账用）。
    fn model(&self) -> &str;
}

/// 把 `ToolCallDelta` 折叠成完整工具调用列表（按 index 顺序）。
#[derive(Debug, Default)]
pub struct ToolCallAccumulator {
    slots: Vec<ToolCallSlot>,
}

#[derive(Debug, Default, Clone)]
struct ToolCallSlot {
    id: String,
    name: String,
    arguments: String,
}

impl ToolCallAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// 应用一个增量。
    pub fn apply(&mut self, index: usize, id: Option<&str>, name: Option<&str>, args_delta: &str) {
        if self.slots.len() <= index {
            self.slots.resize(index + 1, ToolCallSlot::default());
        }
        let slot = &mut self.slots[index];
        if let Some(id) = id
            && !id.is_empty()
        {
            slot.id = id.to_string();
        }
        if let Some(name) = name
            && !name.is_empty()
        {
            slot.name.push_str(name);
        }
        slot.arguments.push_str(args_delta);
    }

    /// 是否有任何工具调用。
    pub fn is_empty(&self) -> bool {
        self.slots
            .iter()
            .all(|slot| slot.name.is_empty() && slot.arguments.is_empty())
    }

    /// 取出完整调用；缺失 id 的槽会被丢弃（无法回填工具结果）。
    pub fn finish(self) -> Vec<ToolCall> {
        self.slots
            .into_iter()
            .filter(|slot| !slot.name.is_empty() || !slot.arguments.is_empty())
            .map(|slot| ToolCall {
                id: if slot.id.is_empty() {
                    wc_core::ids::new_id("call")
                } else {
                    slot.id
                },
                name: slot.name,
                arguments: slot.arguments,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_round_trips() {
        for role in [Role::System, Role::User, Role::Assistant, Role::Tool] {
            assert_eq!(Role::parse(role.as_str()), Some(role));
        }
        assert_eq!(Role::parse("nope"), None);
    }

    #[test]
    fn message_constructors_set_expected_fields() {
        let system = ChatMessage::system("be nice");
        assert_eq!(system.role, Role::System);
        assert!(system.tool_calls.is_empty());

        let tool = ChatMessage::tool_result("call_1", "ok");
        assert_eq!(tool.role, Role::Tool);
        assert_eq!(tool.tool_call_id.as_deref(), Some("call_1"));

        let assistant = ChatMessage::assistant_with_tools(
            "",
            vec![ToolCall {
                id: "call_1".into(),
                name: "ls".into(),
                arguments: "{}".into(),
            }],
        );
        assert_eq!(assistant.tool_calls.len(), 1);
    }

    #[test]
    fn accumulator_joins_streamed_arguments_by_index() {
        let mut accumulator = ToolCallAccumulator::new();
        accumulator.apply(0, Some("call_a"), Some("read"), "");
        accumulator.apply(0, None, None, "{\"path\":");
        accumulator.apply(0, None, None, "\"a.txt\"}");
        accumulator.apply(1, Some("call_b"), Some("ls"), "{}");
        assert!(!accumulator.is_empty());

        let calls = accumulator.finish();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_a");
        assert_eq!(calls[0].name, "read");
        assert_eq!(calls[0].arguments, "{\"path\":\"a.txt\"}");
        assert_eq!(calls[1].name, "ls");
    }

    #[test]
    fn accumulator_handles_name_split_across_chunks() {
        let mut accumulator = ToolCallAccumulator::new();
        accumulator.apply(0, Some("call_x"), Some("gre"), "");
        accumulator.apply(0, None, Some("p"), "{}");
        let calls = accumulator.finish();
        assert_eq!(calls[0].name, "grep");
    }

    #[test]
    fn accumulator_synthesises_missing_call_id() {
        let mut accumulator = ToolCallAccumulator::new();
        accumulator.apply(0, None, Some("ls"), "{}");
        let calls = accumulator.finish();
        assert!(calls[0].id.starts_with("call_"), "{}", calls[0].id);
    }

    #[test]
    fn usage_total_sums_input_and_output() {
        let usage = Usage {
            input: 10,
            output: 5,
            cache_read: 3,
        };
        assert_eq!(usage.total(), 15);
    }
}
