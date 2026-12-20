//! 共享的流式解析骨架：SSE（`data:` 行）与 AWS event-stream（Bedrock Converse）。
//!
//! 各家协议的事件格式不同，但「按帧切分 → 交 JSON 解析器 → 产出 [`AssistantEvent`]」
//! 这一步共用，所以抽出来避免三份重复实现与三份 bug。

use std::collections::VecDeque;
use std::pin::Pin;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::Stream;
use serde_json::Value;
use tokio::sync::OwnedSemaphorePermit;

use crate::error::LlmError;
use crate::types::AssistantEvent;
/// 上游字节流（已把 `reqwest::Error` 映射成 `LlmError`）。
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Vec<u8>, LlmError>> + Send>>;

/// 单帧解析器：把一个 JSON 帧转成若干事件。
pub type FrameFn = Box<dyn FnMut(&Value) -> Result<Vec<AssistantEvent>, LlmError> + Send>;

/// 帧解析器：吃一段原始字节，把解析出的事件推进 `pending`（内部自行缓冲残帧）。
pub type FrameParser =
    Box<dyn FnMut(&[u8], &mut VecDeque<Result<AssistantEvent, LlmError>>) + Send>;

/// 把字节流包成 `ProviderStream`：带总超时、并发许可与帧解析器。
pub fn framed_stream(
    inner: ByteStream,
    total: Duration,
    permit: Option<OwnedSemaphorePermit>,
    parser: FrameParser,
) -> Pin<Box<dyn Stream<Item = Result<AssistantEvent, LlmError>> + Send>> {
    let state = StreamState {
        inner,
        pending: VecDeque::new(),
        parser,
        finished: false,
        deadline: tokio::time::Instant::now() + total,
        _permit: permit,
    };
    Box::pin(futures_util::stream::unfold(state, next_event))
}

struct StreamState {
    inner: ByteStream,
    pending: VecDeque<Result<AssistantEvent, LlmError>>,
    parser: FrameParser,
    finished: bool,
    deadline: tokio::time::Instant,
    _permit: Option<OwnedSemaphorePermit>,
}

async fn next_event(
    mut state: StreamState,
) -> Option<(Result<AssistantEvent, LlmError>, StreamState)> {
    loop {
        if let Some(event) = state.pending.pop_front() {
            return Some((event, state));
        }
        if state.finished {
            return None;
        }
        match tokio::time::timeout_at(state.deadline, state.inner.next()).await {
            Err(_) => {
                state.finished = true;
                return Some((
                    Err(LlmError::Transient("流式响应总超时".to_string())),
                    state,
                ));
            }
            Ok(None) => {
                state.finished = true;
                return state.pending.pop_front().map(|event| (event, state));
            }
            Ok(Some(Err(error))) => {
                state.finished = true;
                return Some((Err(error), state));
            }
            Ok(Some(Ok(bytes))) => {
                let parser = &mut state.parser;
                parser(&bytes, &mut state.pending);
            }
        }
    }
}

/// 构造 SSE 解析器：按空行切帧，取 `data:` 行交 `parse` 解析。
///
/// - 忽略注释行（`: ping`）与 `event:` / `id:` 行；
/// - `data: [DONE]` 跳过（流的结束由 EOF 决定）。
pub fn sse_parser(mut parse: FrameFn) -> FrameParser {
    let mut buffer: Vec<u8> = Vec::new();
    Box::new(
        move |chunk: &[u8], pending: &mut VecDeque<Result<AssistantEvent, LlmError>>| {
            buffer.extend_from_slice(chunk);
            if buffer.windows(2).any(|pair| pair == b"\r\n") {
                let text = String::from_utf8_lossy(&buffer).replace("\r\n", "\n");
                buffer = text.into_bytes();
            }
            while let Some(position) = find_double_newline(&buffer) {
                let block: Vec<u8> = buffer.drain(..position + 2).collect();
                parse_block(&block, &mut parse, pending);
            }
        },
    )
}

fn find_double_newline(buffer: &[u8]) -> Option<usize> {
    buffer.windows(2).position(|window| window == b"\n\n")
}

fn parse_block(
    block: &[u8],
    parse: &mut FrameFn,
    pending: &mut VecDeque<Result<AssistantEvent, LlmError>>,
) {
    let text = String::from_utf8_lossy(block);
    for line in text.lines() {
        let line = line.trim();
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let payload = data.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        match serde_json::from_str::<Value>(payload) {
            Err(error) => pending.push_back(Err(LlmError::BadStream(format!(
                "SSE 帧不是 JSON: {error}"
            )))),
            Ok(value) => match parse(&value) {
                Ok(events) => {
                    for event in events {
                        pending.push_back(Ok(event));
                    }
                }
                Err(error) => pending.push_back(Err(error)),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;

    fn text_parser() -> FrameParser {
        sse_parser(Box::new(|value: &Value| {
            Ok(vec![AssistantEvent::TextDelta(
                value["x"].as_str().unwrap_or("").to_string(),
            )])
        }))
    }

    #[test]
    fn frames_split_across_chunks_and_crlf_are_handled() {
        let mut parser = text_parser();
        let mut pending = VecDeque::new();
        parser(b"data: {\"x\":\"he\"}\n\ndata: {\"x\":\"ll", &mut pending);
        assert_eq!(pending.len(), 1, "半帧不应产出事件");
        assert_eq!(
            pending.pop_front().unwrap().unwrap(),
            AssistantEvent::TextDelta("he".into())
        );

        parser(b"o\"}\r\n\r\n", &mut pending);
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending.pop_front().unwrap().unwrap(),
            AssistantEvent::TextDelta("llo".into())
        );
    }

    #[test]
    fn comment_and_metadata_lines_are_ignored() {
        let mut parser = text_parser();
        let mut pending = VecDeque::new();
        parser(
            b": ping\n\nevent: message\ndata: {\"x\":\"ok\"}\n\n",
            &mut pending,
        );
        assert_eq!(pending.len(), 1);
        assert!(pending.pop_front().unwrap().is_ok());
    }

    #[test]
    fn invalid_json_becomes_bad_stream_error() {
        let mut parser = text_parser();
        let mut pending = VecDeque::new();
        parser(b"data: {not json}\n\n", &mut pending);
        let item = pending.pop_front().unwrap();
        assert!(matches!(item, Err(LlmError::BadStream(_))), "{item:?}");
    }

    #[test]
    fn done_marker_is_skipped() {
        let mut parser = text_parser();
        let mut pending = VecDeque::new();
        parser(b"data: {\"x\":\"a\"}\n\ndata: [DONE]\n\n", &mut pending);
        assert_eq!(pending.len(), 1);
    }

    #[tokio::test]
    async fn framed_stream_yields_events_then_ends_on_eof() {
        let inner: ByteStream = Box::pin(stream::iter(vec![
            Ok(b"data: {\"x\":\"a\"}\n\n".to_vec()),
            Ok(b"data: {\"x\":\"b\"}\n\n".to_vec()),
        ]));
        let mut events = framed_stream(inner, Duration::from_secs(5), None, text_parser());
        let mut collected = Vec::new();
        while let Some(item) = events.next().await {
            collected.push(item.unwrap());
        }
        assert_eq!(
            collected,
            vec![
                AssistantEvent::TextDelta("a".into()),
                AssistantEvent::TextDelta("b".into())
            ]
        );
    }

    #[tokio::test]
    async fn framed_stream_surfaces_upstream_errors() {
        let inner: ByteStream =
            Box::pin(stream::iter(vec![Err(LlmError::Transient("boom".into()))]));
        let mut events = framed_stream(inner, Duration::from_secs(5), None, text_parser());
        let item = events.next().await.unwrap();
        assert!(matches!(item, Err(LlmError::Transient(_))), "{item:?}");
    }
}
