//! 共享数据通道的消息信封（§3.5）。
//!
//! 信封是「唯一事实源」的行格式：`seq` 由写入方在事务内分配，`payload` 只放摘要
//! （≤ [`MAX_PAYLOAD_BYTES`]），完整文本走证据库或 `messages` 表。

use serde::{Deserialize, Serialize};

/// 单条 `payload` 序列化后的上限（字节）。超限由发布方截断并打标记。
pub const MAX_PAYLOAD_BYTES: usize = 8 * 1024;

/// 通道名：计划 / 执行 / 评估 / 压缩 / 系统。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    Plan,
    Execution,
    Eval,
    Context,
    System,
}

impl Channel {
    /// 稳定字符串形式（用于 SSE 事件名与查询参数）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Execution => "execution",
            Self::Eval => "eval",
            Self::Context => "context",
            Self::System => "system",
        }
    }

    /// 解析通道名（大小写不敏感）。
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "plan" => Some(Self::Plan),
            "execution" => Some(Self::Execution),
            "eval" => Some(Self::Eval),
            "context" => Some(Self::Context),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

impl std::fmt::Display for Channel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 已知 `kind` 清单（附录 A.4 的机器可读版本；新增 kind 必须同时改文档与前端渲染表）。
pub const KNOWN_KINDS: &[(&str, &str)] = &[
    ("plan", "task.created"),
    ("plan", "task.status"),
    ("plan", "instruction.issued"),
    ("plan", "plan.revised"),
    ("execution", "tool.call"),
    ("execution", "tool.result"),
    ("execution", "subagent.spawned"),
    ("execution", "subagent.status"),
    ("execution", "subagent.finished"),
    ("execution", "error"),
    ("execution", "retry"),
    ("execution", "summary"),
    ("execution", "approval.requested"),
    ("execution", "approval.resolved"),
    ("execution", "question.asked"),
    ("execution", "question.answered"),
    ("execution", "delegate.started"),
    ("execution", "delegate.done"),
    ("eval", "evaluation.result"),
    ("eval", "feedback"),
    ("eval", "goal.outcome"),
    ("context", "compaction.started"),
    ("context", "compaction.done"),
    ("context", "compaction.skipped"),
    ("system", "run.state"),
    ("system", "role.call"),
    ("system", "role.fallback"),
    ("system", "notice"),
    ("system", "error"),
    ("system", "done"),
];

/// 是否在已知清单内（未登记的 kind 允许发布，但会被记为告警以便及早发现拼写问题）。
pub fn is_known_kind(channel: Channel, kind: &str) -> bool {
    KNOWN_KINDS
        .iter()
        .any(|(owner, name)| *owner == channel.as_str() && *name == kind)
}

/// 待落库的通道消息（`seq` 与 `ts` 由写入方填）。
#[derive(Debug, Clone, PartialEq)]
pub struct NewChannelMessage {
    pub session_id: String,
    pub run_id: Option<String>,
    pub channel: Channel,
    pub kind: String,
    pub actor: String,
    pub task_id: Option<String>,
    pub corr_id: Option<String>,
    pub payload: serde_json::Value,
}

impl NewChannelMessage {
    /// 构造一条消息：`session_id` / `channel` / `kind` / `actor` / `payload` 必填。
    pub fn new(
        session_id: impl Into<String>,
        channel: Channel,
        kind: impl Into<String>,
        actor: impl Into<String>,
        payload: serde_json::Value,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            run_id: None,
            channel,
            kind: kind.into(),
            actor: actor.into(),
            task_id: None,
            corr_id: None,
            payload,
        }
    }

    pub fn with_run(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }

    pub fn with_task(mut self, task_id: impl Into<String>) -> Self {
        self.task_id = Some(task_id.into());
        self
    }

    pub fn with_corr(mut self, corr_id: impl Into<String>) -> Self {
        self.corr_id = Some(corr_id.into());
        self
    }
}

/// 已落库的通道消息（= SSE 一帧的 `data`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelMessage {
    pub seq: i64,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub channel: Channel,
    pub kind: String,
    pub actor: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corr_id: Option<String>,
    /// Unix 毫秒。
    pub ts: i64,
    pub payload: serde_json::Value,
}

impl ChannelMessage {
    /// SSE 事件名：`<channel>.<kind>`。
    pub fn event_name(&self) -> String {
        format!("{}.{}", self.channel.as_str(), self.kind)
    }
}

/// 通道查询过滤条件（`channel` / `task_id` / `corr_id` / `kind` 任意组合）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelFilter {
    pub channel: Option<Channel>,
    pub kind: Option<String>,
    pub task_id: Option<String>,
    pub corr_id: Option<String>,
}

impl ChannelFilter {
    pub fn is_empty(&self) -> bool {
        self.channel.is_none()
            && self.kind.is_none()
            && self.task_id.is_none()
            && self.corr_id.is_none()
    }
}

/// 把超限的 `payload` 压到上限内：优先截断字符串字段并打 `truncated: true`。
///
/// 返回 `true` 表示做过截断。最后一道闸是把 `payload` 换成一条 `notice` 式的摘要，
/// 因为通道里绝不能出现无界消息（§3.5「消息体上限」）。
pub fn cap_payload(payload: &mut serde_json::Value) -> bool {
    let original_bytes = serialized_len(payload);
    if original_bytes <= MAX_PAYLOAD_BYTES {
        return false;
    }
    if truncate_strings(payload, 2 * 1024)
        && mark_truncated(payload)
        && serialized_len(payload) <= MAX_PAYLOAD_BYTES
    {
        return true;
    }
    // 结构本身太宽（大量字段/数组）：整体替换为可诊断的摘要。
    let summary = summarize(payload);
    *payload = serde_json::json!({
        "truncated": true,
        "original_bytes": original_bytes,
        "summary": summary,
    });
    true
}

fn serialized_len(payload: &serde_json::Value) -> usize {
    serde_json::to_vec(payload)
        .map(|bytes| bytes.len())
        .unwrap_or(0)
}

fn truncate_strings(value: &mut serde_json::Value, limit: usize) -> bool {
    match value {
        serde_json::Value::String(text) => {
            if text.chars().count() > limit {
                *text = text.chars().take(limit).collect::<String>() + "…";
                true
            } else {
                false
            }
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= truncate_strings(item, limit);
            }
            changed
        }
        serde_json::Value::Object(map) => {
            let mut changed = false;
            for (_, item) in map.iter_mut() {
                changed |= truncate_strings(item, limit);
            }
            changed
        }
        _ => false,
    }
}

fn mark_truncated(payload: &mut serde_json::Value) -> bool {
    match payload {
        serde_json::Value::Object(map) => {
            map.insert("truncated".into(), serde_json::Value::Bool(true));
            true
        }
        _ => false,
    }
}

fn summarize(payload: &serde_json::Value) -> String {
    let text = serde_json::to_string(payload).unwrap_or_default();
    let preview: String = text.chars().take(200).collect();
    format!("{preview}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_round_trips_through_string() {
        for channel in [
            Channel::Plan,
            Channel::Execution,
            Channel::Eval,
            Channel::Context,
            Channel::System,
        ] {
            assert_eq!(Channel::parse(channel.as_str()), Some(channel));
            assert_eq!(
                Channel::parse(&channel.as_str().to_ascii_uppercase()),
                Some(channel)
            );
        }
        assert_eq!(Channel::parse("nope"), None);
    }

    #[test]
    fn envelope_serializes_with_expected_field_names() {
        let message = ChannelMessage {
            seq: 42,
            session_id: "s_1".into(),
            run_id: Some("r_1".into()),
            channel: Channel::Execution,
            kind: "tool.result".into(),
            actor: "execution_manager".into(),
            task_id: Some("T2".into()),
            corr_id: Some("call_1".into()),
            ts: 1_766_220_000_123,
            payload: serde_json::json!({ "tool_call_id": "call_1", "status": "ok" }),
        };
        let json = serde_json::to_value(&message).unwrap();
        assert_eq!(json["seq"], 42);
        assert_eq!(json["channel"], "execution");
        assert_eq!(json["kind"], "tool.result");
        assert_eq!(json["ts"], 1_766_220_000_123i64);
        assert_eq!(message.event_name(), "execution.tool.result");
        let back: ChannelMessage = serde_json::from_value(json).unwrap();
        assert_eq!(back, message);
    }

    #[test]
    fn optional_fields_are_omitted_not_null() {
        let message = ChannelMessage {
            seq: 1,
            session_id: "s_1".into(),
            run_id: None,
            channel: Channel::System,
            kind: "notice".into(),
            actor: "run_manager".into(),
            task_id: None,
            corr_id: None,
            ts: 0,
            payload: serde_json::json!({}),
        };
        let json = serde_json::to_value(&message).unwrap();
        assert!(json.get("run_id").is_none());
        assert!(json.get("corr_id").is_none());
    }

    #[test]
    fn known_kinds_cover_every_channel_and_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for (channel, kind) in KNOWN_KINDS {
            assert!(
                Channel::parse(channel).is_some(),
                "unknown channel {channel}"
            );
            assert!(
                seen.insert((*channel, *kind)),
                "duplicate kind {channel}.{kind}"
            );
        }
        for channel in [
            Channel::Plan,
            Channel::Execution,
            Channel::Eval,
            Channel::Context,
            Channel::System,
        ] {
            assert!(
                KNOWN_KINDS
                    .iter()
                    .any(|(owner, _)| *owner == channel.as_str())
            );
        }
        assert!(is_known_kind(Channel::Execution, "tool.result"));
        assert!(!is_known_kind(Channel::Plan, "tool.result"));
    }

    #[test]
    fn payload_under_limit_is_untouched() {
        let mut payload = serde_json::json!({ "summary": "cargo test ok", "evidence_id": "ev_1" });
        let before = payload.clone();
        assert!(!cap_payload(&mut payload));
        assert_eq!(payload, before);
    }

    #[test]
    fn oversized_payload_is_truncated_and_marked() {
        let mut payload = serde_json::json!({
            "summary": "x".repeat(20_000),
            "tool_call_id": "call_1",
        });
        assert!(cap_payload(&mut payload));
        assert_eq!(payload["truncated"], true);
        assert!(payload["summary"].as_str().unwrap().chars().count() <= 2049);
        assert!(
            serde_json::to_vec(&payload).unwrap().len() <= MAX_PAYLOAD_BYTES,
            "capped payload still over limit"
        );
    }

    #[test]
    fn wide_payload_falls_back_to_summary() {
        let mut payload =
            serde_json::json!({ "items": (0..4000).map(|i| i.to_string()).collect::<Vec<_>>() });
        assert!(cap_payload(&mut payload));
        assert_eq!(payload["truncated"], true);
        assert!(payload["original_bytes"].as_u64().unwrap() > MAX_PAYLOAD_BYTES as u64);
        assert!(serde_json::to_vec(&payload).unwrap().len() <= MAX_PAYLOAD_BYTES);
    }
}
