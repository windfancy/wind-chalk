//! 消息正文的持久化格式（`messages.content_json`）与 `ChatMessage` 的互转。

use serde::{Deserialize, Serialize};

use wc_llm::{ChatMessage, Role, ToolCall};

use crate::report::RunReport;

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
    /// 消息种类：当前仅 `run_report`（运行完成报告）；普通消息为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// 完成报告的结构化载荷（仅 `kind = "run_report"` 时存在，供前端渲染报告卡片）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<RunReport>,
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
            kind: None,
            report: None,
        }
    }

    /// 工具结果消息（无工具名，旧调用点兼容）。
    pub fn tool_result(tool_call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: None,
            kind: None,
            report: None,
        }
    }

    /// 带工具名的工具结果消息（持久化工具名供 Google functionResponse 等协议使用）。
    pub fn tool_result_named(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            text: text.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: Some(tool_name.into()),
            kind: None,
            report: None,
        }
    }

    /// 运行完成报告消息（`kind = "run_report"`）：正文为结论，结构化载荷供前端渲染卡片。
    pub fn report(report: RunReport) -> Self {
        Self {
            text: report.conclusion.clone(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
            kind: Some(crate::report::REPORT_CONTENT_KIND.to_string()),
            report: Some(report),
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

/// 清洗消息序列里的工具调用配对（DB 历史加载后与请求发出前统一执行）：
/// - 给没有对应工具结果的 assistant `tool_calls` 补一条中断占位结果；
/// - 丢弃找不到对应 tool_call 的孤儿 `tool` 消息；
/// - 为缺失 `tool_name` 的 tool 消息从同轮 assistant 的 tool_calls 反查补齐。
///
/// 返回补入的占位结果条数（诊断用）。
pub fn sanitize_tool_pairing(messages: &mut Vec<ChatMessage>) -> usize {
    use std::collections::{HashMap, HashSet};
    // 1) 全局 call_id -> tool_name 映射
    let mut names: HashMap<String, String> = HashMap::new();
    let mut known: HashSet<String> = HashSet::new();
    for message in messages.iter() {
        if message.role == Role::Assistant {
            for call in &message.tool_calls {
                names.insert(call.id.clone(), call.name.clone());
                known.insert(call.id.clone());
            }
        }
    }
    // 2) 删除孤儿 tool 消息 + 补齐 tool_name
    messages.retain_mut(|message| {
        if message.role != Role::Tool {
            return true;
        }
        let Some(id) = message.tool_call_id.as_deref() else {
            return false;
        };
        if !known.contains(id) {
            return false;
        }
        if message.tool_name.is_none() {
            message.tool_name = names.get(id).cloned();
        }
        true
    });
    // 3) 给无结果的 tool_call 补占位结果（紧随该 assistant 的连续 tool 消息之后）
    let mut rebuilt: Vec<ChatMessage> = Vec::with_capacity(messages.len());
    let mut index = 0usize;
    let mut inserted = 0usize;
    while index < messages.len() {
        let message = messages[index].clone();
        let calls = if message.role == Role::Assistant {
            message.tool_calls.clone()
        } else {
            Vec::new()
        };
        rebuilt.push(message);
        index += 1;
        if calls.is_empty() {
            continue;
        }
        // 收集紧随其后的连续 tool 结果
        let mut answered: HashSet<String> = HashSet::new();
        while index < messages.len() && messages[index].role == Role::Tool {
            if let Some(id) = messages[index].tool_call_id.clone() {
                answered.insert(id);
            }
            rebuilt.push(messages[index].clone());
            index += 1;
        }
        for call in calls {
            if answered.contains(&call.id) {
                continue;
            }
            rebuilt.push(ChatMessage::tool_result_named(
                call.id.clone(),
                call.name.clone(),
                "（该工具调用已中断，未返回结果）",
            ));
            inserted += 1;
        }
    }
    *messages = rebuilt;
    inserted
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
    fn sanitize_fills_missing_results_and_drops_orphan_tools() {
        let tool = wc_llm::ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            arguments: "{}".into(),
        };
        let mut messages = vec![
            ChatMessage::user("hi"),
            ChatMessage::assistant_with_tools("", vec![tool.clone()]),
            ChatMessage {
                role: Role::Tool,
                content: "orphan".into(),
                tool_calls: Vec::new(),
                tool_call_id: Some("call_x".into()),
                tool_name: None,
            },
            ChatMessage::user("next"),
        ];
        let inserted = sanitize_tool_pairing(&mut messages);
        assert_eq!(inserted, 1);
        assert_eq!(messages.len(), 4, "孤儿 tool 被删，缺失结果被补上");
        assert_eq!(messages[2].role, Role::Tool);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(messages[2].tool_name.as_deref(), Some("read"));
        assert_eq!(messages[3].role, Role::User);
    }

    #[test]
    fn converts_to_chat_message() {
        let content = MessageContent::tool_result("call_9", "output");
        let message = content.to_chat_message(Role::Tool);
        assert_eq!(message.role, Role::Tool);
        assert_eq!(message.tool_call_id.as_deref(), Some("call_9"));
        assert_eq!(message.content, "output");
    }

    #[test]
    fn report_message_keeps_kind_and_payload_through_json() {
        let report = RunReport {
            run_id: "r1".into(),
            outcome: "completed".into(),
            conclusion: "运行已完成".into(),
            objective: None,
            turns: 1,
            duration_ms: 10,
            usage: crate::report::ReportUsage {
                input: 1,
                output: 2,
                cache_read: 0,
                cache_creation: 0,
                total: 3,
            },
            plan: crate::report::ReportPlanStats {
                total: 0,
                done: 0,
                failed: 0,
                skipped: 0,
                in_progress: 0,
                failed_nodes: Vec::new(),
            },
            facts: Vec::new(),
            tasks: Vec::new(),
            evidence_ids: Vec::new(),
            error: None,
            suggestions: Vec::new(),
            generated_at: "2026-01-01T00:00:00Z".into(),
            regenerated: false,
        };
        let content = MessageContent::report(report.clone());
        let parsed = MessageContent::from_json(&content.to_json());
        assert_eq!(parsed.kind.as_deref(), Some(crate::report::REPORT_CONTENT_KIND));
        assert_eq!(parsed.report, Some(report));
        assert_eq!(parsed.text, "运行已完成");
        // 报告消息进 LLM 上下文时只带正文，不带结构化载荷。
        let chat = parsed.to_chat_message(Role::Assistant);
        assert_eq!(chat.content, "运行已完成");
    }
}
