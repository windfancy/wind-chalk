//! Provider 共用的 HTTP 基础设施：客户端构造、带重试的发送、错误读取。

use std::time::Duration;

use wc_core::profile::Timeouts;

use crate::error::{LlmError, classify_status};

/// 错误响应体最多读这么多字节。
pub const MAX_ERROR_BODY: usize = 8 * 1024;
/// 默认重试次数（首字节之前）。
pub const DEFAULT_MAX_RETRIES: usize = 3;

/// 每个 provider 的 HTTP 策略。
#[derive(Debug, Clone)]
pub struct HttpPolicy {
    pub timeouts: Timeouts,
    pub max_retries: usize,
    pub backoff_base: Duration,
}

impl HttpPolicy {
    pub fn new(timeouts: Timeouts) -> Self {
        Self {
            timeouts,
            max_retries: DEFAULT_MAX_RETRIES,
            backoff_base: Duration::from_secs(1),
        }
    }

    pub fn with_backoff_base(mut self, base: Duration) -> Self {
        self.backoff_base = base;
        self
    }

    pub fn with_max_retries(mut self, retries: usize) -> Self {
        self.max_retries = retries;
        self
    }
}

/// 按 profile 的超时构造 HTTP 客户端。
pub fn build_client(timeouts: &Timeouts) -> Result<reqwest::Client, LlmError> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(timeouts.connect_s))
        .build()
        .map_err(|error| LlmError::Config(format!("构建 HTTP 客户端失败: {error}")))
}

/// 发送请求并在「首字节之前」按策略重试（429 / 5xx / 连接失败）。
///
/// `make_request` 每次重试都会重新构造请求（`RequestBuilder` 不是 `Clone`）。
pub async fn send_with_retry<F>(
    policy: &HttpPolicy,
    mut make_request: F,
) -> Result<reqwest::Response, LlmError>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        let response = match tokio::time::timeout(
            Duration::from_secs(policy.timeouts.first_byte_s),
            make_request().send(),
        )
        .await
        {
            Err(_) => Err(LlmError::Transient(format!(
                "首字节超时（{}s）",
                policy.timeouts.first_byte_s
            ))),
            Ok(Err(error)) => Err(transport_error(&error)),
            Ok(Ok(response)) => {
                let status = response.status().as_u16();
                if (200..300).contains(&status) {
                    return Ok(response);
                }
                let retry_after_s = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|text| text.trim().parse::<u64>().ok());
                let body = read_limited(response, MAX_ERROR_BODY).await;
                Err(classify_status(status, &body, retry_after_s))
            }
        };

        match response {
            Ok(response) => return Ok(response),
            Err(error) if error.retryable() && attempt <= policy.max_retries => {
                let delay = retry_delay(&error, policy.backoff_base, attempt);
                tracing::warn!(%error, attempt, ?delay, "模型请求失败，准备重试");
                tokio::time::sleep(delay).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// 重试退避：限流带 `Retry-After` 时按它等，否则指数退避。
pub fn retry_delay(error: &LlmError, base: Duration, attempt: usize) -> Duration {
    if let LlmError::RateLimited {
        retry_after_s: Some(seconds),
        ..
    } = error
    {
        return Duration::from_secs(*seconds);
    }
    let factor = 1u32 << attempt.min(4).saturating_sub(1);
    base * factor
}

/// 传输层错误 → `LlmError`（消息先脱敏）。
pub fn transport_error(error: &reqwest::Error) -> LlmError {
    let text = wc_core::redact::scrub_secrets(&error.to_string());
    if error.is_timeout() {
        LlmError::Transient(format!("连接超时: {text}"))
    } else if error.is_connect() {
        LlmError::Transient(format!("连接失败: {text}"))
    } else {
        LlmError::Transient(format!("传输错误: {text}"))
    }
}

/// 读响应体，最多 `limit` 字节。
pub async fn read_limited(response: reqwest::Response, limit: usize) -> String {
    use futures_util::StreamExt;
    let mut collected: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(bytes) = chunk else { break };
        let room = limit.saturating_sub(collected.len());
        if room == 0 {
            break;
        }
        collected.extend_from_slice(&bytes[..room.min(bytes.len())]);
        if collected.len() >= limit {
            break;
        }
    }
    String::from_utf8_lossy(&collected).to_string()
}

/// 把响应包成字节流（`reqwest::Error` → `LlmError`）。
pub fn byte_stream(response: reqwest::Response) -> crate::sse::ByteStream {
    use futures_util::StreamExt;
    Box::pin(response.bytes_stream().map(|chunk| {
        chunk
            .map(|bytes| bytes.to_vec())
            .map_err(|error| LlmError::Transient(format!("流读取失败: {error}")))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_is_exponential_and_respects_retry_after() {
        let base = Duration::from_millis(100);
        let transient = LlmError::Transient("x".into());
        assert_eq!(retry_delay(&transient, base, 1), Duration::from_millis(100));
        assert_eq!(retry_delay(&transient, base, 2), Duration::from_millis(200));
        assert_eq!(retry_delay(&transient, base, 3), Duration::from_millis(400));
        assert_eq!(retry_delay(&transient, base, 9), Duration::from_millis(800));

        let limited = LlmError::RateLimited {
            message: "slow".into(),
            retry_after_s: Some(7),
        };
        assert_eq!(retry_delay(&limited, base, 1), Duration::from_secs(7));
    }

    #[test]
    fn policy_defaults_match_plan() {
        let policy = HttpPolicy::new(Timeouts::default());
        assert_eq!(policy.max_retries, 3);
        assert_eq!(policy.backoff_base, Duration::from_secs(1));
        let local = HttpPolicy::new(Timeouts::local_default());
        assert_eq!(local.timeouts.first_byte_s, 120);
        assert_eq!(local.timeouts.total_s, 300);
    }
}
