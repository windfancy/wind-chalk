//! 问答通道（§5.5）：`ask_question` 挂起等待人工回答，有超时。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 一次 `ask_question` 请求。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuestionRequest {
    pub question_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub tool_call_id: String,
    /// `{"question": "...", "options": ["..."]?}`。
    pub prompt: Value,
    pub expires_at_ms: u64,
}

/// 问答处理器：挂起等人工。返回 `None` 表示超时/被取消（模型会收到「用户未回答」）。
#[async_trait]
pub trait QuestionHandler: Send + Sync {
    async fn ask(&self, request: QuestionRequest) -> Option<String>;
}

/// 无人接问答的默认实现（直接按未回答返回）。
pub struct NoQuestions;

#[async_trait]
impl QuestionHandler for NoQuestions {
    async fn ask(&self, _request: QuestionRequest) -> Option<String> {
        None
    }
}

/// 从 `ask_question` 的参数里抽出要展示给用户的问题与选项。
pub fn normalize_prompt(args: &Value) -> Result<Value, String> {
    let question = args
        .get("question")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "ask_question 需要非空的 question 字段".to_string())?;
    let mut prompt = serde_json::json!({ "question": question });
    if let Some(options) = args.get("options").and_then(|value| value.as_array()) {
        let list: Vec<Value> = options
            .iter()
            .filter_map(|value| value.as_str())
            .map(|text| Value::String(text.to_string()))
            .collect();
        if !list.is_empty() {
            prompt["options"] = Value::Array(list);
        }
    }
    Ok(prompt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prompt_requires_question_and_keeps_options() {
        assert!(normalize_prompt(&json!({})).is_err());
        assert!(normalize_prompt(&json!({ "question": "  " })).is_err());
        let prompt = normalize_prompt(&json!({
            "question": "选哪个方案？",
            "options": ["A", "B", 3]
        }))
        .unwrap();
        assert_eq!(prompt["question"], "选哪个方案？");
        assert_eq!(prompt["options"], json!(["A", "B"]));
        let plain = normalize_prompt(&json!({ "question": "继续吗" })).unwrap();
        assert!(plain.get("options").is_none());
        assert_eq!(plain["question"], "继续吗");
    }
}
