//! 令牌桶限速器（算法移植自 `cli-masscan/src/scan/rate.rs`，同步阻塞改为 tokio async）。
//!
//! 纯计算核 `acquire(now)` 返回需要等待的时长，由调用方用 `tokio::time::sleep` 驱动，
//! 避免在 tokio worker 线程上做 `std::thread::sleep`。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct TokenBucket {
    rate: f64,
    capacity: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(rate: f64, capacity: f64) -> Self {
        let rate = if rate.is_finite() && rate > 0.0 {
            rate
        } else {
            1.0
        };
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
    /// 短临界区互斥锁：只在纯计算 `acquire(now)` 期间持有，绝不在锁内 sleep。
    states: Mutex<HashMap<String, TokenBucket>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 按每分钟请求数限流；`per_minute <= 0` 表示不限。
    ///
    /// 锁内只做纯计算拿到等待时长后立即放锁，等待在锁外用 `select!(sleep, cancel)` 完成；
    /// 桶速率随设置热更新（per_minute 变化时重建容量/速率）。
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
        loop {
            if cancel.is_cancelled() {
                return false;
            }
            let wait = {
                let mut states = match self.states.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let bucket = states
                    .entry(key.to_string())
                    .or_insert_with(|| TokenBucket::new(rate, rate.max(1.0)));
                if (bucket.rate - rate).abs() > f64::EPSILON {
                    bucket.rate = rate;
                    bucket.capacity = rate.max(1.0);
                    bucket.tokens = bucket.tokens.min(bucket.capacity);
                }
                bucket.acquire(Instant::now())
            };
            match wait {
                None => return true,
                Some(wait) => {
                    tokio::select! {
                        _ = cancel.cancelled() => return false,
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
            }
        }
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

    #[tokio::test]
    async fn slow_bucket_does_not_block_other_keys() {
        let limiter = std::sync::Arc::new(RateLimiter::new());
        let cancel = tokio_util::sync::CancellationToken::new();
        // 独占 k1 的全部令牌（1 次/分钟）
        assert!(limiter.take("k1", 1, &cancel).await);
        // k1 第二次要等 ~60s：放到后台任务里阻塞
        let limiter_clone = limiter.clone();
        let cancel_clone = cancel.clone();
        let waiting = tokio::spawn(async move {
            limiter_clone.take("k1", 1, &cancel_clone).await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        // 其它 key 立即拿到令牌，不被 k1 的等待卡住
        let started = Instant::now();
        assert!(limiter.take("k2", 60, &cancel).await);
        assert!(started.elapsed() < Duration::from_millis(500));
        cancel.cancel();
        assert!(!waiting.await.unwrap());
    }

    #[tokio::test]
    async fn rate_update_takes_effect() {
        let limiter = RateLimiter::new();
        let cancel = tokio_util::sync::CancellationToken::new();
        // 先以极低速率拿空令牌，再调高速率应立即放行
        assert!(limiter.take("k", 1, &cancel).await);
        assert!(limiter.take("k", 6000, &cancel).await);
    }
}
