//! 消息正文的持久化格式（`messages.content_json`）与 `ChatMessage` 的互转。

use serde::{Deserialize, Serialize};

use wc_llm::{ChatMessage, Role, ToolCall};

/// `messages.content_json` 的结构。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageContent {
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// 工具结果对应的工具名（Gemini/Bedrock 的 functionResponse 需要）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

impl MessageContent {
    /// 纯文本消息。
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    /// 带工具调用的助手消息。
    pub fn with_tools(text: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            text: text.into(),
            tool_calls,
            tool_call_id: None,
            tool_name: None,
        }
    }

    /// 工具结果消息。
    pub fn tool_result(tool_call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: None,
        }
    }

    /// 序列化为入库字符串。
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{\"text\":\"\"}".to_string())
    }

    /// 从入库字符串解析（坏数据退化为纯文本）。
    pub fn from_json(text: &str) -> Self {
        serde_json::from_str(text).unwrap_or_else(|_| Self::text(text))
    }

    /// 转成发给模型的 `ChatMessage`。
    pub fn to_chat_message(&self, role: Role) -> ChatMessage {
        ChatMessage {
            role,
            content: self.text.clone(),
            tool_calls: self.tool_calls.clone(),
            tool_call_id: self.tool_call_id.clone(),
            tool_name: self.tool_name.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_json() {
        let content = MessageContent::with_tools(
            "thinking",
            vec![ToolCall {
                id: "call_1".into(),
                name: "ls".into(),
                arguments: "{}".into(),
            }],
        );
        let json = content.to_json();
        assert_eq!(MessageContent::from_json(&json), content);
    }

    #[test]
    fn malformed_json_degrades_to_plain_text() {
        let content = MessageContent::from_json("not json at all");
        assert_eq!(content.text, "not json at all");
        assert!(content.tool_calls.is_empty());
    }

    #[test]
    fn converts_to_chat_message() {
        let content = MessageContent::tool_result("call_9", "output");
        let message = content.to_chat_message(Role::Tool);
        assert_eq!(message.role, Role::Tool);
        assert_eq!(message.tool_call_id.as_deref(), Some("call_9"));
        assert_eq!(message.content, "output");
    }
}
