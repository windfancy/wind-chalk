//! 运行期的预算与循环检测（§5.3 / §附录 A.1）。

use serde_json::Value;

use wc_tools::{canonical_json, scope_key};

/// 升级目标（§4.8）：默认 `pause`（暂停等人工，不默默外发）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationTarget {
    Pause,
    CloudExecutor,
}

impl EscalationTarget {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "pause" => Some(Self::Pause),
            "cloud_executor" => Some(Self::CloudExecutor),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::CloudExecutor => "cloud_executor",
        }
    }
}

/// 升级配置（§4.8）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EscalationConfig {
    /// `escalation.enabled`（关 = 严格本地模式）。
    pub enabled: bool,
    /// `escalation.target`。
    pub target: EscalationTarget,
    /// `escalation.tool_args_failures`（0 = 关）。
    pub tool_args_failures: usize,
}

impl Default for EscalationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            target: EscalationTarget::Pause,
            tool_args_failures: 3,
        }
    }
}

impl EscalationConfig {
    /// 是否该因连续工具参数解析失败而升级。
    pub fn args_failures_tripped(&self, consecutive_failures: usize) -> bool {
        self.enabled
            && self.tool_args_failures > 0
            && consecutive_failures >= self.tool_args_failures
    }
}

/// 循环命中后的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopAction {
    /// 注入提示（复用 reflect nudge），继续跑。
    Notice,
    /// 暂停运行，等人工。
    Pause,
    /// 直接失败。
    Fail,
}

impl LoopAction {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "notice" => Some(Self::Notice),
            "pause" => Some(Self::Pause),
            "fail" => Some(Self::Fail),
            _ => None,
        }
    }
}

/// 预算（运行级）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// token 上限（`limits.budget_tokens`，0 = 不限）。
    pub max_tokens: u64,
    /// 轮次上限（`limits.max_turns`）。
    pub max_turns: usize,
    /// 预留收尾轮次：接近上限时提前提示模型收尾。
    pub reserve_turns: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            max_tokens: 0,
            max_turns: 40,
            reserve_turns: 2,
        }
    }
}

impl Budget {
    /// 从设置快照构造。
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<Value>) -> Self {
        let max_tokens = wc_core::settings::int_or(
            lookup("limits.budget_tokens").as_ref(),
            "limits.budget_tokens",
        )
        .max(0) as u64;
        let max_turns =
            wc_core::settings::int_or(lookup("limits.max_turns").as_ref(), "limits.max_turns")
                .max(1) as usize;
        Self {
            max_tokens,
            max_turns,
            reserve_turns: 2,
        }
    }

    /// token 是否已超限。
    pub fn tokens_exhausted(&self, spent: u64) -> bool {
        self.max_tokens > 0 && spent >= self.max_tokens
    }

    /// 轮次是否已耗尽。
    pub fn turns_exhausted(&self, turns: usize) -> bool {
        turns >= self.max_turns
    }

    /// 是否进入收尾区（剩余轮次 ≤ reserve）。
    pub fn in_wrap_up(&self, turns: usize) -> bool {
        self.max_turns.saturating_sub(turns) <= self.reserve_turns && turns > 0
    }
}

/// 循环检测：同签名 + 同结果连续重复计数（§5.3）。
#[derive(Debug, Default)]
pub struct LoopDetector {
    /// 上一次的 (签名, 结果哈希) 与连续次数。
    last: Option<(String, String, usize)>,
    /// 同签名累计触发提示的次数（避免反复刷同一个签名）。
    nudges: Vec<(String, usize)>,
}

/// 一次工具结果登记后的判定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopVerdict {
    /// 正常。
    Ok,
    /// 连续重复达到阈值（`count` 次）。
    Repeated { count: usize, signature: String },
}

impl LoopDetector {
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一次工具调用结果，返回是否命中循环。
    pub fn observe(
        &mut self,
        tool: &str,
        args: &Value,
        workdir: &str,
        result_text: &str,
        threshold: usize,
    ) -> LoopVerdict {
        let signature = format!(
            "{tool}:{}:{}",
            scope_key(tool, args, workdir),
            canonical_json(args)
        );
        let result_hash = wc_tools::args_hash("result", &Value::String(result_text.to_string()));
        let count = match &self.last {
            Some((last_signature, last_hash, count))
                if *last_signature == signature && *last_hash == result_hash =>
            {
                count + 1
            }
            _ => 1,
        };
        self.last = Some((signature.clone(), result_hash, count));
        if threshold > 0 && count >= threshold {
            LoopVerdict::Repeated { count, signature }
        } else {
            LoopVerdict::Ok
        }
    }

    /// 同一个签名是否已经提示过（避免同签名刷屏）。
    pub fn should_nudge(&mut self, signature: &str) -> bool {
        if self.nudges.iter().any(|(sig, _)| sig == signature) {
            return false;
        }
        self.nudges.push((signature.to_string(), 1));
        true
    }

    /// 写操作/状态变更类工具应当重置计数（调用本方法）。
    pub fn reset(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn budget_thresholds() {
        let budget = Budget {
            max_tokens: 1_000,
            max_turns: 5,
            reserve_turns: 2,
        };
        assert!(!budget.tokens_exhausted(999));
        assert!(budget.tokens_exhausted(1_000));
        assert!(!budget.turns_exhausted(4));
        assert!(budget.turns_exhausted(5));
        // 收尾区：剩余 ≤ 2 轮
        assert!(!budget.in_wrap_up(2));
        assert!(budget.in_wrap_up(3));
        assert!(budget.in_wrap_up(4));

        // max_tokens=0 表示不限
        let unlimited = Budget {
            max_tokens: 0,
            ..budget
        };
        assert!(!unlimited.tokens_exhausted(u64::MAX));
    }

    #[test]
    fn budget_reads_settings_registry_defaults() {
        let budget = Budget::from_lookup(|_| None);
        assert_eq!(budget.max_tokens, 0);
        assert_eq!(budget.max_turns, 40);
        let budget = Budget::from_lookup(|key| match key {
            "limits.budget_tokens" => Some(json!(2_000_000)),
            "limits.max_turns" => Some(json!(10)),
            _ => None,
        });
        assert_eq!(budget.max_tokens, 2_000_000);
        assert_eq!(budget.max_turns, 10);
    }

    #[test]
    fn loop_detector_counts_identical_signature_and_result() {
        let mut detector = LoopDetector::new();
        let args = json!({ "path": "a.txt" });
        assert_eq!(
            detector.observe("read", &args, "/w", "same output", 3),
            LoopVerdict::Ok
        );
        assert_eq!(
            detector.observe("read", &args, "/w", "same output", 3),
            LoopVerdict::Ok
        );
        match detector.observe("read", &args, "/w", "same output", 3) {
            LoopVerdict::Repeated { count, signature } => {
                assert_eq!(count, 3);
                assert!(signature.starts_with("read:"));
            }
            other => panic!("应命中循环: {other:?}"),
        }
    }

    #[test]
    fn different_result_or_arguments_reset_the_streak() {
        let mut detector = LoopDetector::new();
        let args = json!({ "path": "a.txt" });
        detector.observe("read", &args, "/w", "out-1", 3);
        detector.observe("read", &args, "/w", "out-1", 3);
        // 结果变了 → 重新计数
        assert_eq!(
            detector.observe("read", &args, "/w", "out-2", 3),
            LoopVerdict::Ok
        );
        // 参数变了 → 重新计数
        let other = json!({ "path": "b.txt" });
        assert_eq!(
            detector.observe("read", &other, "/w", "out-2", 3),
            LoopVerdict::Ok
        );
        // 连续三次相同 → 命中
        detector.observe("read", &other, "/w", "out-2", 3);
        assert!(matches!(
            detector.observe("read", &other, "/w", "out-2", 3),
            LoopVerdict::Repeated { .. }
        ));
    }

    #[test]
    fn nudges_fire_once_per_signature_and_reset_clears_streak() {
        let mut detector = LoopDetector::new();
        assert!(detector.should_nudge("sig-a"));
        assert!(!detector.should_nudge("sig-a"), "同签名不重复提示");
        assert!(detector.should_nudge("sig-b"));

        let args = json!({ "command": "ls" });
        detector.observe("bash", &args, "", "same", 3);
        detector.observe("bash", &args, "", "same", 3);
        detector.reset();
        assert_eq!(
            detector.observe("bash", &args, "", "same", 3),
            LoopVerdict::Ok,
            "reset 后重新计数"
        );
    }

    #[test]
    fn loop_action_parses() {
        assert_eq!(LoopAction::parse("notice"), Some(LoopAction::Notice));
        assert_eq!(LoopAction::parse("PAUSE"), Some(LoopAction::Pause));
        assert_eq!(LoopAction::parse("fail"), Some(LoopAction::Fail));
        assert_eq!(LoopAction::parse("nope"), None);
    }

    #[test]
    fn escalation_defaults_to_pause_and_trips_at_threshold() {
        let config = EscalationConfig::default();
        assert!(config.enabled);
        assert_eq!(config.target, EscalationTarget::Pause);
        assert_eq!(config.target.as_str(), "pause");
        assert!(!config.args_failures_tripped(2));
        assert!(config.args_failures_tripped(3));

        // 关掉单项或整体都不触发
        let disabled = EscalationConfig {
            tool_args_failures: 0,
            ..config
        };
        assert!(!disabled.args_failures_tripped(10));
        let strict_local = EscalationConfig {
            enabled: false,
            ..config
        };
        assert!(!strict_local.args_failures_tripped(10));

        assert_eq!(
            EscalationTarget::parse("cloud_executor"),
            Some(EscalationTarget::CloudExecutor)
        );
        assert_eq!(EscalationTarget::parse("nope"), None);
    }
}
