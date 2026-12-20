//! 口令与会话鉴权（M4，§9.1）：Argon2id 口令哈希、Web 会话 cookie、登录限速。
//!
//! 只在「非回环绑定」或 `auth = required` 时生效；回环 + `auto` 下仍是本机免登录。

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use sha2::{Digest, Sha256};

use wc_core::clock;

/// Web 会话 cookie 名。
pub const SESSION_COOKIE: &str = "wc_session";
/// Web 会话有效期（天）。
pub const SESSION_TTL_DAYS: u64 = 7;
/// 登录限速：窗口（秒）内最多失败次数。
pub const LOGIN_WINDOW_SECS: u64 = 300;
/// 登录限速：窗口内允许的失败次数。
pub const LOGIN_MAX_FAILURES: usize = 5;

/// 一次请求的鉴权身份（中间件写进 request extensions）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthUser {
    /// 用户名（免登录模式为 `local`，API token 为 `api-token`）。
    pub name: String,
    /// 是否已通过鉴权（免登录模式下恒为 true）。
    pub authenticated: bool,
    /// 鉴权方式：`local` / `bearer` / `session` / `anonymous`。
    pub via: &'static str,
}

impl AuthUser {
    pub fn local() -> Self {
        Self {
            name: "local".to_string(),
            authenticated: true,
            via: "local",
        }
    }

    pub fn anonymous() -> Self {
        Self {
            name: String::new(),
            authenticated: false,
            via: "anonymous",
        }
    }
}

/// 用 Argon2id（默认参数：19 MiB / t=2 / p=1）哈希口令，返回 PHC 字符串。
pub fn hash_password(password: &str) -> Result<String, String> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|error| format!("口令哈希失败: {error}"))
}

/// 校验口令（任何解析/校验失败都算不匹配）。
pub fn verify_password(password_hash: &str, password: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(password_hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// 随机 token（十六进制）。
pub fn random_token(bytes: usize) -> Result<String, String> {
    let mut buffer = vec![0u8; bytes];
    getrandom::getrandom(&mut buffer).map_err(|error| format!("熵源不可用: {error}"))?;
    Ok(hex::encode(buffer))
}

/// token 的 sha256 十六进制（库里只存这个）。
pub fn token_hash(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}

/// 会话过期时间（RFC3339 UTC 毫秒文本）。
pub fn session_expiry_ms(now_ms: u64) -> u64 {
    now_ms + SESSION_TTL_DAYS * 24 * 3600 * 1000
}

/// 构造 `Set-Cookie` 值（HttpOnly + SameSite=Strict + Path=/；`secure` 为 HTTPS 场景加 `Secure`）。
pub fn session_cookie(token: &str, max_age_secs: u64, secure: bool) -> String {
    let secure_flag = if secure { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age_secs}{secure_flag}"
    )
}

/// 立即过期的 cookie（登出用）。
pub fn clear_session_cookie(secure: bool) -> String {
    let secure_flag = if secure { "; Secure" } else { "" };
    format!("{SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{secure_flag}")
}

/// 对不存在的用户也跑一次等价的 Argon2id 校验，避免登录计时侧信道泄露用户名是否存在。
pub fn dummy_verify(password: &str) {
    use std::sync::OnceLock;
    static DUMMY_HASH: OnceLock<String> = OnceLock::new();
    let hash = DUMMY_HASH
        .get_or_init(|| hash_password("wind-chalk-dummy-password-for-timing").unwrap_or_default());
    if !hash.is_empty() {
        let _ = verify_password(hash, password);
    }
}

/// 从 `Cookie` 头里取某个 cookie 的值。
pub fn cookie_value(header: &str, name: &str) -> Option<String> {
    for part in header.split(';') {
        let part = part.trim();
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        if key.trim() == name {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// 恒定时间字符串比较（长度不同直接 false）。
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// 登录失败限速（按用户名计；进程内存，重启清零）。
#[derive(Debug, Default)]
pub struct LoginLimiter {
    failures: Mutex<HashMap<String, VecDeque<u64>>>,
}

impl LoginLimiter {
    /// 检查是否被限速。被限速时返回建议的重试等待秒数。
    pub fn check(&self, username: &str) -> Result<(), u64> {
        let now = clock::now_ms();
        let window_ms = LOGIN_WINDOW_SECS * 1000;
        let Ok(mut guard) = self.failures.lock() else {
            return Ok(());
        };
        let queue = guard.entry(username.to_string()).or_default();
        while queue
            .front()
            .is_some_and(|ts| now.saturating_sub(*ts) > window_ms)
        {
            queue.pop_front();
        }
        if queue.len() >= LOGIN_MAX_FAILURES {
            let oldest = queue.front().copied().unwrap_or(now);
            let retry_ms = (oldest + window_ms).saturating_sub(now);
            return Err(retry_ms.div_ceil(1000).max(1));
        }
        Ok(())
    }

    /// 记一次失败。
    pub fn record_failure(&self, username: &str) {
        let now = clock::now_ms();
        if let Ok(mut guard) = self.failures.lock() {
            guard
                .entry(username.to_string())
                .or_default()
                .push_back(now);
        }
    }

    /// 登录成功：清空该用户的失败记录。
    pub fn clear(&self, username: &str) {
        if let Ok(mut guard) = self.failures.lock() {
            guard.remove(username);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_hash_round_trips_and_rejects_wrong_password() {
        let hash = hash_password("correct horse battery").unwrap();
        assert!(hash.starts_with("$argon2"), "{hash}");
        assert!(verify_password(&hash, "correct horse battery"));
        assert!(!verify_password(&hash, "wrong password"));
        assert!(!verify_password("not-a-phc-string", "x"));
    }

    #[test]
    fn same_password_hashes_differ_because_of_random_salt() {
        let a = hash_password("pw-1234567890").unwrap();
        let b = hash_password("pw-1234567890").unwrap();
        assert_ne!(a, b);
        assert!(verify_password(&a, "pw-1234567890"));
        assert!(verify_password(&b, "pw-1234567890"));
    }

    #[test]
    fn tokens_and_cookies() {
        let token = random_token(32).unwrap();
        assert_eq!(token.len(), 64);
        assert_ne!(token, random_token(32).unwrap());
        assert_eq!(token_hash(&token).len(), 64);
        assert_ne!(token_hash(&token), token, "库里只存哈希");

        let cookie = session_cookie(&token, 604_800, false);
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("SameSite=Strict"));
        assert!(cookie.contains("Max-Age=604800"));
        assert!(cookie.contains("Path=/"));
        assert!(!cookie.contains("Secure"), "非 HTTPS 不带 Secure");
        assert!(session_cookie(&token, 60, true).contains("; Secure"));

        let header = format!("theme=dark; {SESSION_COOKIE}={token}; other=1");
        assert_eq!(
            cookie_value(&header, SESSION_COOKIE).as_deref(),
            Some(token.as_str())
        );
        assert_eq!(cookie_value(&header, "theme").as_deref(), Some("dark"));
        assert_eq!(cookie_value(&header, "missing"), None);
        assert_eq!(
            cookie_value(&format!("{SESSION_COOKIE}="), SESSION_COOKIE),
            None
        );
        assert!(clear_session_cookie(false).contains("Max-Age=0"));
        assert!(clear_session_cookie(true).contains("Secure"));
    }

    #[test]
    fn constant_time_eq_behaves_like_eq() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
        assert!(constant_time_eq("", ""));
    }

    #[test]
    fn limiter_locks_after_five_failures_and_clears_on_success() {
        let limiter = LoginLimiter::default();
        for _ in 0..LOGIN_MAX_FAILURES {
            assert!(limiter.check("alice").is_ok());
            limiter.record_failure("alice");
        }
        let wait = limiter.check("alice").unwrap_err();
        assert!(wait > 0 && wait <= LOGIN_WINDOW_SECS);
        // 其他用户名不受影响
        assert!(limiter.check("bob").is_ok());
        // 成功登录后清空
        limiter.clear("alice");
        assert!(limiter.check("alice").is_ok());
    }
}
