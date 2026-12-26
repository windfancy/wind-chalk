//! 调用统计（写用量台账 / 通道事件用）。

use wc_core::roles::Role;
use wc_llm::Usage;

/// 一次角色调用的统计。
#[derive(Debug, Clone, PartialEq)]
pub struct CallStats {
    pub role: Role,
    pub profile: String,
    pub model: String,
    pub is_local: bool,
    pub usage: Usage,
    /// profile 级自定义计价。
    pub pricing: Option<wc_core::profile::Pricing>,
    /// 降级过程中被跳过/失败的 profile 名。
    pub fallbacks: Vec<String>,
}

impl CallStats {
    /// 从 `wc_llm::CallMeta` 构造。
    pub fn from_meta(meta: &wc_llm::CallMeta) -> Self {
        Self {
            role: meta.role,
            profile: meta.profile.clone(),
            model: meta.model.clone(),
            is_local: meta.is_local,
            usage: meta.usage,
            pricing: meta.pricing.clone(),
            fallbacks: meta.fallbacks.clone(),
        }
    }

    /// token 总量。
    pub fn total_tokens(&self) -> u64 {
        self.usage.total()
    }

    /// 是否发生过降级。
    pub fn degraded(&self) -> bool {
        !self.fallbacks.is_empty()
    }

    /// 写 `system.role.call` 事件的 payload。
    pub fn to_event_payload(&self, turn: Option<usize>) -> serde_json::Value {
        serde_json::json!({
            "role": self.role.as_str(),
            "profile": self.profile,
            "model": self.model,
            "is_local": self.is_local,
            "turn": turn,
            "usage": {
                "input": self.usage.input,
                "output": self.usage.output,
                "cache_read": self.usage.cache_read,
                "cache_creation": self.usage.cache_creation,
            },
            "status": if self.degraded() { "fallback" } else { "ok" },
            "fallbacks": self.fallbacks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_payload_carries_role_usage_and_fallback_status() {
        let stats = CallStats {
            role: Role::Compactor,
            profile: "cheap".into(),
            model: "cheap-model".into(),
            is_local: true,
            usage: Usage {
                input: 100,
                output: 20,
                cache_read: 0,
                cache_creation: 0,
            },
            fallbacks: vec!["pro".into()],
            pricing: None,
        };
        assert!(stats.degraded());
        assert_eq!(stats.total_tokens(), 120);
        let payload = stats.to_event_payload(Some(3));
        assert_eq!(payload["role"], "compactor");
        assert_eq!(payload["status"], "fallback");
        assert_eq!(payload["is_local"], true);
        assert_eq!(payload["usage"]["input"], 100);
        assert_eq!(payload["turn"], 3);
    }

    #[test]
    fn success_without_fallbacks_is_ok() {
        let stats = CallStats {
            role: Role::Digest,
            profile: "local".into(),
            model: "m".into(),
            is_local: true,
            usage: Usage::default(),
            fallbacks: vec![],
            pricing: None,
        };
        assert!(!stats.degraded());
        assert_eq!(stats.to_event_payload(None)["status"], "ok");
    }
}
