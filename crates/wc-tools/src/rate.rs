//! 令牌桶限速器（算法移植自 `cli-masscan/src/scan/rate.rs`，同步阻塞改为 tokio async）。
//!
//! 纯计算核 `acquire(now)` 返回需要等待的时长，由调用方用 `tokio::time::sleep` 驱动，
//! 避免在 tokio worker 线程上做 `std::thread::sleep`。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tokio::sync::Mutex as AsyncMutex;

#[derive(Clone, Debug)]
pub struct TokenBucket {
    rate: f64,
    capacity: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(rate: f64, capacity: f64) -> Self {
        let rate = if rate.is_finite() && rate > 0.0 { rate } else { 1.0 };
        let capacity = capacity.max(1.0);
        Self {
            rate,
            capacity,
            tokens: capacity,
            last: Instant::now(),
        }
    }

    /// 消费一个令牌；令牌不足时返回需要等待的时长，不睡眠。
    pub fn acquire(&mut self, now: Instant) -> Option<Duration> {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.rate).min(self.capacity);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            None
        } else {
            Some(Duration::from_secs_f64((1.0 - self.tokens) / self.rate))
        }
    }

    /// 异步等待直到拿到令牌；遵守取消令牌。
    pub async fn acquire_async(&mut self, cancel: &tokio_util::sync::CancellationToken) -> bool {
        loop {
            if cancel.is_cancelled() {
                return false;
            }
            match self.acquire(Instant::now()) {
                None => return true,
                Some(wait) => tokio::select! {
                    _ = cancel.cancelled() => return false,
                    _ = tokio::time::sleep(wait.min(Duration::from_secs(1))) => {}
                },
            }
        }
    }
}

/// 按 bucket key 分桶的共享限速器（`rate_policy` 的运行时载体）。
#[derive(Debug, Default)]
pub struct RateLimiter {
    states: AsyncMutex<HashMap<String, TokenBucket>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 按每分钟请求数限流；`per_minute <= 0` 表示不限。
    pub async fn take(
        &self,
        key: &str,
        per_minute: i64,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> bool {
        if per_minute <= 0 {
            return true;
        }
        let rate = per_minute as f64 / 60.0;
        let mut states = self.states.lock().await;
        let bucket = states
            .entry(key.to_string())
            .or_insert_with(|| TokenBucket::new(rate, rate.max(1.0)));
        bucket.acquire_async(cancel).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_tokens_allow_burst() {
        let mut bucket = TokenBucket::new(10.0, 5.0);
        let now = Instant::now();
        for _ in 0..5 {
            assert!(bucket.acquire(now).is_none());
        }
        assert!(bucket.acquire(now).is_some());
    }

    #[test]
    fn refill_over_time() {
        let mut bucket = TokenBucket::new(100.0, 1.0);
        let now = Instant::now();
        assert!(bucket.acquire(now).is_none());
        assert!(bucket.acquire(now).is_some());
        let later = now + Duration::from_millis(20);
        assert!(bucket.acquire(later).is_none());
    }

    #[test]
    fn fractional_rate() {
        let mut bucket = TokenBucket::new(0.5, 1.0);
        let now = Instant::now();
        assert!(bucket.acquire(now).is_none());
        let wait = bucket.acquire(now).unwrap();
        assert!((wait.as_secs_f64() - 2.0).abs() < 0.01);
    }

    #[tokio::test]
    async fn shared_limiter_honours_cancellation() {
        let limiter = RateLimiter::new();
        let cancel = tokio_util::sync::CancellationToken::new();
        let token = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            token.cancel();
        });
        assert!(limiter.take("k", 60, &cancel).await);
        assert!(!limiter.take("k", 60, &cancel).await);
    }
}
