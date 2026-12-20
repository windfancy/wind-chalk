//! Provider 层错误与 HTTP/流错误的归类（§4.3 / §7.4 错误码）。

use wc_core::ErrorCode;

/// 模型调用错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LlmError {
    /// 上下文超限：调用方应压缩后重试一次（`E_CONTEXT_OVERFLOW`）。
    #[error("上下文超限: {0}")]
    ContextOverflow(String),
    /// 限流（429）：带 `Retry-After` 时按其退避。
    #[error("限流: {message}")]
    RateLimited {
        message: String,
        retry_after_s: Option<u64>,
    },
    /// 可重试的临时错误（5xx / 连接失败 / 总超时）。
    #[error("临时错误: {0}")]
    Transient(String),
    /// 不可重试的错误（4xx / 鉴权 / 模型不存在）。
    #[error("永久错误: {0}")]
    Permanent(String),
    /// JSON 输出不合法（提取后仍解析不了）。
    #[error("JSON 不合法: {0}")]
    JsonInvalid(String),
    /// JSON 修复重试后仍不合法。
    #[error("JSON 修复失败: {0}")]
    JsonRepairFailed(String),
    /// 流解析失败（SSE 帧不是合法 JSON、协议不符）。
    #[error("流解析失败: {0}")]
    BadStream(String),
    /// 调用被取消。
    #[error("已取消")]
    Cancelled,
    /// 配置错误（协议未实现、参数不合法）。
    #[error("配置错误: {0}")]
    Config(String),
}

impl LlmError {
    /// 对外稳定错误码。
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::ContextOverflow(_) => ErrorCode::ContextOverflow,
            Self::RateLimited { .. } => ErrorCode::ProviderRateLimited,
            Self::JsonInvalid(_) => ErrorCode::JsonInvalid,
            Self::JsonRepairFailed(_) => ErrorCode::JsonRepairFailed,
            Self::Transient(_) => ErrorCode::ProviderError,
            Self::Permanent(_) => ErrorCode::ProviderError,
            Self::BadStream(_) => ErrorCode::ProviderBadStream,
            Self::Cancelled => ErrorCode::Cancelled,
            Self::Config(_) => ErrorCode::Validation,
        }
    }

    /// 是否值得重试（在真正开始流式输出之前）。
    pub fn retryable(&self) -> bool {
        matches!(self, Self::RateLimited { .. } | Self::Transient(_))
    }

    /// 消息摘要（进通道/日志前由 `wc_core::redact` 再洗一遍）。
    pub fn summary(&self) -> String {
        self.to_string()
    }
}

/// 把 HTTP 状态码 + 响应体归类成 `LlmError`。
///
/// 上下文超限各家措辞不同，这里按常见片段识别；认不出来就当永久错误（不盲目重试）。
pub fn classify_status(status: u16, body: &str, retry_after_s: Option<u64>) -> LlmError {
    let lowered = body.to_ascii_lowercase();
    let looks_like_overflow = [
        "context_length_exceeded",
        "context length",
        "maximum context",
        "too many tokens",
        "exceeds the context",
        "prompt is too long",
        "input is too long",
        "reduce the length",
    ]
    .iter()
    .any(|needle| lowered.contains(needle));

    match status {
        429 => LlmError::RateLimited {
            message: truncate(body, 300),
            retry_after_s,
        },
        400 | 413 | 422 if looks_like_overflow => LlmError::ContextOverflow(truncate(body, 300)),
        401 | 403 => LlmError::Permanent(format!("鉴权失败({status}): {}", truncate(body, 300))),
        408 => LlmError::Transient(format!("请求超时(408): {}", truncate(body, 300))),
        500..=599 => LlmError::Transient(format!("上游错误({status}): {}", truncate(body, 300))),
        _ if looks_like_overflow => LlmError::ContextOverflow(truncate(body, 300)),
        _ => LlmError::Permanent(format!("请求被拒绝({status}): {}", truncate(body, 300))),
    }
}

fn truncate(text: &str, limit: usize) -> String {
    let text = wc_core::redact::scrub_secrets(text);
    if text.chars().count() <= limit {
        text
    } else {
        text.chars().take(limit).collect::<String>() + "…"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_retryability() {
        assert_eq!(
            LlmError::ContextOverflow("x".into()).code(),
            ErrorCode::ContextOverflow
        );
        assert_eq!(
            LlmError::RateLimited {
                message: "x".into(),
                retry_after_s: None
            }
            .code(),
            ErrorCode::ProviderRateLimited
        );
        assert_eq!(
            LlmError::BadStream("x".into()).code(),
            ErrorCode::ProviderBadStream
        );
        assert!(LlmError::Transient("x".into()).retryable());
        assert!(
            LlmError::RateLimited {
                message: "x".into(),
                retry_after_s: Some(1)
            }
            .retryable()
        );
        assert!(!LlmError::Permanent("x".into()).retryable());
        assert!(!LlmError::ContextOverflow("x".into()).retryable());
    }

    #[test]
    fn overflow_is_detected_from_vendor_specific_wording() {
        let cases = [
            r#"{"error":{"code":"context_length_exceeded","message":"..."}}"#,
            r#"{"error":"This model's maximum context length is 32768 tokens"}"#,
            r#"{"message":"prompt is too long: 210000 tokens"}"#,
            r#"{"detail":"Input is too long for requested model."}"#,
        ];
        for body in cases {
            let error = classify_status(400, body, None);
            assert!(
                matches!(error, LlmError::ContextOverflow(_)),
                "body={body} -> {error:?}"
            );
        }
    }

    #[test]
    fn status_classification_covers_rate_limit_auth_and_upstream() {
        assert!(matches!(
            classify_status(429, "slow down", Some(7)),
            LlmError::RateLimited {
                retry_after_s: Some(7),
                ..
            }
        ));
        assert!(matches!(
            classify_status(401, "bad key", None),
            LlmError::Permanent(_)
        ));
        assert!(matches!(
            classify_status(503, "oops", None),
            LlmError::Transient(_)
        ));
        assert!(matches!(
            classify_status(404, "no such model", None),
            LlmError::Permanent(_)
        ));
    }

    #[test]
    fn secrets_in_error_bodies_are_scrubbed() {
        let error = classify_status(401, "invalid key: sk-live-secret-123", None);
        let text = error.summary();
        assert!(!text.contains("sk-live-secret-123"), "{text}");
    }
}
