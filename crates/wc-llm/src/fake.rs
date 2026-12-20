//! 假 Provider：单测与 agent 测试用（记录调用、按脚本回放事件）。

use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use futures_util::stream;

use crate::error::LlmError;
use crate::types::{AssistantEvent, ChatRequest, Provider, ProviderStream};

/// 一次脚本化回复。
#[derive(Debug, Clone)]
pub enum FakeReply {
    /// 依次产出这些事件后正常结束。
    Events(Vec<AssistantEvent>),
    /// 直接失败（在 `stream()` 阶段返回，模拟首字节前的错误）。
    Error(LlmError),
}

impl FakeReply {
    /// 便捷构造：一段文本回复。
    pub fn text(text: &str) -> Self {
        Self::Events(vec![
            AssistantEvent::TextDelta(text.to_string()),
            AssistantEvent::Finish {
                reason: Some("stop".to_string()),
            },
        ])
    }

    /// 便捷构造：一次工具调用。
    pub fn tool_call(id: &str, name: &str, arguments: &str) -> Self {
        Self::Events(vec![
            AssistantEvent::ToolCallDelta {
                index: 0,
                id: Some(id.to_string()),
                name: Some(name.to_string()),
                arguments_delta: arguments.to_string(),
            },
            AssistantEvent::Finish {
                reason: Some("tool_calls".to_string()),
            },
        ])
    }
}

/// 按脚本回放的 Provider。
#[derive(Debug)]
pub struct FakeProvider {
    model: String,
    replies: Mutex<VecDeque<FakeReply>>,
    repeat: Option<FakeReply>,
    calls: Mutex<Vec<ChatRequest>>,
}

impl FakeProvider {
    /// 新建；`replies` 按消费顺序回放。
    pub fn new(model: &str, replies: Vec<FakeReply>) -> Self {
        Self {
            model: model.to_string(),
            replies: Mutex::new(replies.into()),
            repeat: None,
            calls: Mutex::new(Vec::new()),
        }
    }

    /// 脚本用尽后无限回放同一条回复（压缩/摘要类角色会被调用未知次）。
    pub fn repeating(model: &str, reply: FakeReply) -> Self {
        Self {
            model: model.to_string(),
            replies: Mutex::new(VecDeque::new()),
            repeat: Some(reply),
            calls: Mutex::new(Vec::new()),
        }
    }

    /// 已经收到的请求（按顺序）。
    pub fn calls(&self) -> Vec<ChatRequest> {
        self.calls
            .lock()
            .map(|calls| calls.clone())
            .unwrap_or_default()
    }

    /// 剩余脚本条数。
    pub fn remaining(&self) -> usize {
        self.replies
            .lock()
            .map(|replies| replies.len())
            .unwrap_or(0)
    }
}

#[async_trait]
impl Provider for FakeProvider {
    async fn stream(&self, request: ChatRequest) -> Result<ProviderStream, LlmError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(request);
        }
        let reply = self
            .replies
            .lock()
            .ok()
            .and_then(|mut replies| replies.pop_front())
            .or_else(|| self.repeat.clone())
            .ok_or_else(|| LlmError::Config("FakeProvider 脚本已用尽".to_string()))?;
        match reply {
            FakeReply::Error(error) => Err(error),
            FakeReply::Events(events) => Ok(Box::pin(stream::iter(events.into_iter().map(Ok)))),
        }
    }

    fn model(&self) -> &str {
        &self.model
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    #[tokio::test]
    async fn replays_script_and_records_calls() {
        let provider = FakeProvider::new("fake-model", vec![FakeReply::text("hello")]);
        let stream = provider
            .stream(ChatRequest {
                messages: vec![crate::types::ChatMessage::user("hi")],
                ..ChatRequest::default()
            })
            .await
            .unwrap();
        let events: Vec<_> = stream.map(|item| item.unwrap()).collect().await;
        assert!(events.contains(&AssistantEvent::TextDelta("hello".into())));
        assert_eq!(provider.calls().len(), 1);
        assert_eq!(provider.model(), "fake-model");
        assert_eq!(provider.remaining(), 0);
    }

    #[tokio::test]
    async fn repeating_provider_never_runs_out() {
        let provider = FakeProvider::repeating("fake-model", FakeReply::text("again"));
        for _ in 0..3 {
            let stream = provider
                .stream(ChatRequest {
                    messages: vec![crate::types::ChatMessage::user("hi")],
                    ..ChatRequest::default()
                })
                .await
                .unwrap();
            let events: Vec<_> = stream.map(|item| item.unwrap()).collect().await;
            assert!(events.contains(&AssistantEvent::TextDelta("again".into())));
        }
        assert_eq!(provider.calls().len(), 3);
        assert_eq!(provider.remaining(), 0);
    }

    #[tokio::test]
    async fn runs_out_of_script_with_config_error() {
        let provider = FakeProvider::new("fake-model", vec![]);
        let error = provider
            .stream(ChatRequest::default())
            .await
            .err()
            .expect("脚本用尽应报配置错误");
        assert!(matches!(error, LlmError::Config(_)), "{error:?}");
    }

    #[tokio::test]
    async fn scripted_error_is_returned() {
        let provider = FakeProvider::new(
            "fake-model",
            vec![FakeReply::Error(LlmError::Transient("boom".into()))],
        );
        let error = provider
            .stream(ChatRequest::default())
            .await
            .err()
            .expect("应返回错误");
        assert!(matches!(error, LlmError::Transient(_)), "{error:?}");
    }
}
