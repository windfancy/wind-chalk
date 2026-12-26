//! 角色与绑定（§4.2 / §4.8）：`executor / planner / compactor / memory / digest / worker / approver`。
//!
//! 解析规则（单一口径）：
//! 1. 角色显式绑定（`role_bindings`）；
//! 2. 该角色的 `fallbacks` 列表（按顺序）；
//! 3. `executor` 的绑定；
//! 4. 当前激活 profile（`config_kv: active_profile`）。
//!
//! 去重（首次出现优先）、去环、最多 4 跳；不存在的/已停用的 profile 在解析时跳过并记入
//! `missing`（由调用方发 `system.role.fallback` 事件）。

use serde::{Deserialize, Serialize};

use crate::profile::{FieldProblem, ModelProfile};

/// 降级链最大长度（§4.2）。
pub const MAX_CHAIN_HOPS: usize = 4;

/// 角色集合。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Executor,
    Planner,
    Compactor,
    Memory,
    Digest,
    Worker,
    /// 审批角色：模型自动审批工具调用、证据真实性与 finding 审核建议。
    Approver,
}

impl Role {
    /// 全部角色（稳定顺序，供 UI 与测试遍历）。
    pub const ALL: &'static [Role] = &[
        Role::Executor,
        Role::Planner,
        Role::Compactor,
        Role::Memory,
        Role::Digest,
        Role::Worker,
        Role::Approver,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Executor => "executor",
            Self::Planner => "planner",
            Self::Compactor => "compactor",
            Self::Memory => "memory",
            Self::Digest => "digest",
            Self::Worker => "worker",
            Self::Approver => "approver",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "executor" => Some(Self::Executor),
            "planner" => Some(Self::Planner),
            "compactor" => Some(Self::Compactor),
            "memory" => Some(Self::Memory),
            "digest" => Some(Self::Digest),
            "worker" => Some(Self::Worker),
            "approver" => Some(Self::Approver),
            _ => None,
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一个角色的绑定（`role_bindings` 表的一行）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoleBinding {
    pub role: Role,
    /// profile 名称（唯一名，不是 id）。
    pub profile: String,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub max_output: Option<u32>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub fallbacks: Vec<String>,
}

/// 解析后的一个降级目标。
#[derive(Debug, Clone, PartialEq)]
pub struct RoleTarget {
    /// 这次调用使用的角色（决定参数覆盖的来源）。
    pub role: Role,
    pub profile: String,
    pub temperature: Option<f64>,
    pub max_output: Option<u32>,
    pub thinking: Option<String>,
}

/// 解析结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RoleChain {
    /// 按优先级排列的目标（最多 [`MAX_CHAIN_HOPS`] 个）。
    pub targets: Vec<RoleTarget>,
    /// 因长度上限被截掉的候选（有则发告警）。
    pub truncated: bool,
    /// 引用了不存在或已停用 profile 的名字（去重，按首次出现顺序）。
    pub missing: Vec<String>,
}

impl RoleChain {
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }
}

/// 解析某个角色的降级链。
///
/// `bindings` 只包含已保存的绑定；`active` 是当前激活 profile 名；`available` 是**可用**
/// （存在且启用）的 profile 名集合。
pub fn resolve_chain(
    role: Role,
    bindings: &[RoleBinding],
    active: Option<&str>,
    available: &[String],
) -> RoleChain {
    let mut chain = RoleChain::default();
    let mut seen: Vec<String> = Vec::new();
    let mut candidates: Vec<RoleTarget> = Vec::new();

    let binding_of = |wanted: Role| -> Option<&RoleBinding> {
        bindings.iter().find(|binding| binding.role == wanted)
    };

    let push = |candidates: &mut Vec<RoleTarget>,
                seen: &mut Vec<String>,
                name: &str,
                source: Option<&RoleBinding>| {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        if seen.iter().any(|existing| existing == name) {
            return;
        }
        seen.push(name.to_string());
        // 覆盖参数来自「最先提出这个名字的那条绑定」；`active` 没有覆盖。
        candidates.push(RoleTarget {
            role,
            profile: name.to_string(),
            temperature: source.and_then(|binding| binding.temperature),
            max_output: source.and_then(|binding| binding.max_output),
            thinking: source.and_then(|binding| binding.thinking.clone()),
        });
    };

    if let Some(binding) = binding_of(role) {
        push(&mut candidates, &mut seen, &binding.profile, Some(binding));
        for fallback in &binding.fallbacks {
            push(&mut candidates, &mut seen, fallback, Some(binding));
        }
    }
    if role != Role::Executor
        && let Some(executor) = binding_of(Role::Executor)
    {
        push(
            &mut candidates,
            &mut seen,
            &executor.profile,
            Some(executor),
        );
    }
    if let Some(active) = active {
        push(&mut candidates, &mut seen, active, None);
    }

    for candidate in candidates {
        let usable = available
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&candidate.profile));
        if !usable {
            if !chain
                .missing
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&candidate.profile))
            {
                chain.missing.push(candidate.profile.clone());
            }
            continue;
        }
        if chain.targets.len() >= MAX_CHAIN_HOPS {
            chain.truncated = true;
            continue;
        }
        chain.targets.push(candidate);
    }
    chain
}

/// 保存前的绑定校验（配合 `profiles` 做存在性与能力检查）。
pub fn validate_bindings(bindings: &[RoleBinding], profiles: &[ModelProfile]) -> Vec<FieldProblem> {
    let mut problems = Vec::new();
    let find = |name: &str| {
        profiles
            .iter()
            .find(|profile| profile.name.eq_ignore_ascii_case(name.trim()))
    };

    for binding in bindings {
        let field = format!("roles.{}.profile", binding.role.as_str());
        match find(&binding.profile) {
            None => problems.push(FieldProblem::new(
                field,
                format!("profile 不存在: {}", binding.profile),
            )),
            Some(profile) => {
                if !profile.enabled {
                    problems.push(FieldProblem::new(
                        field,
                        format!("profile 已停用: {}", binding.profile),
                    ));
                }
                if binding.thinking.is_some() && profile.caps.thinking_unsupported() {
                    problems.push(FieldProblem::new(
                        format!("roles.{}.thinking", binding.role.as_str()),
                        format!(
                            "profile {} 的 caps.thinking=none，不能给该角色设置 thinking",
                            profile.name
                        ),
                    ));
                }
            }
        }
        if let Some(temperature) = binding.temperature
            && !(0.0..=2.0).contains(&temperature)
        {
            problems.push(FieldProblem::new(
                format!("roles.{}.temperature", binding.role.as_str()),
                "temperature 必须在 0..2 之间",
            ));
        }
        if let Some(max_output) = binding.max_output
            && max_output < 256
        {
            problems.push(FieldProblem::new(
                format!("roles.{}.max_output", binding.role.as_str()),
                "max_output 不能小于 256",
            ));
        }
        for (index, fallback) in binding.fallbacks.iter().enumerate() {
            if find(fallback).is_none() {
                problems.push(FieldProblem::new(
                    format!("roles.{}.fallbacks[{}]", binding.role.as_str(), index),
                    format!("回退 profile 不存在: {fallback}"),
                ));
            }
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{CacheMode, Caps, Protocol};

    fn profile(name: &str, enabled: bool) -> ModelProfile {
        ModelProfile {
            id: 1,
            name: name.to_string(),
            protocol: Protocol::OpenAi,
            preset: None,
            base_url: "https://api.example.com/v1".into(),
            model: "m".into(),
            api_key_env: None,
            has_key: true,
            context_window: Some(32_000),
            model_max_context: Some(32_000),
            max_output: None,
            temperature: None,
            thinking: None,
            params: serde_json::json!({}),
            timeouts: None,
            concurrency: None,
            caps: Caps {
                cache: CacheMode::Automatic,
                ..Caps::default()
            },
            pricing: None,
            enabled,
        }
    }

    fn binding(role: Role, profile: &str, fallbacks: &[&str]) -> RoleBinding {
        RoleBinding {
            role,
            profile: profile.to_string(),
            temperature: None,
            max_output: None,
            thinking: None,
            fallbacks: fallbacks.iter().map(|name| name.to_string()).collect(),
        }
    }

    fn names(chain: &RoleChain) -> Vec<&str> {
        chain
            .targets
            .iter()
            .map(|target| target.profile.as_str())
            .collect()
    }

    #[test]
    fn role_names_round_trip() {
        for role in Role::ALL {
            assert_eq!(Role::parse(role.as_str()), Some(*role));
            assert_eq!(role.to_string(), role.as_str());
        }
        assert_eq!(Role::parse("EXECUTOR"), Some(Role::Executor));
        assert_eq!(Role::parse("nope"), None);
    }

    #[test]
    fn explicit_binding_wins_then_fallbacks_then_executor_then_active() {
        let available = vec!["pro".into(), "exec".into(), "cheap".into(), "active".into()];
        let bindings = vec![
            binding(Role::Executor, "exec", &[]),
            binding(Role::Planner, "pro", &["cheap"]),
        ];
        let chain = resolve_chain(Role::Planner, &bindings, Some("active"), &available);
        assert_eq!(names(&chain), vec!["pro", "cheap", "exec", "active"]);
        assert!(!chain.truncated);
        assert!(chain.missing.is_empty());
    }

    #[test]
    fn unconfigured_role_falls_back_to_executor_then_active() {
        let available = vec!["exec".into(), "active".into()];
        let bindings = vec![binding(Role::Executor, "exec", &[])];
        let chain = resolve_chain(Role::Compactor, &bindings, Some("active"), &available);
        assert_eq!(names(&chain), vec!["exec", "active"]);
    }

    #[test]
    fn no_bindings_uses_active_profile_only() {
        let available = vec!["active".into()];
        let chain = resolve_chain(Role::Executor, &[], Some("active"), &available);
        assert_eq!(names(&chain), vec!["active"]);
    }

    #[test]
    fn chain_is_deduped_and_capped_at_four_hops() {
        let available: Vec<String> = ["a", "b", "c", "d", "e", "f"]
            .iter()
            .map(|n| n.to_string())
            .collect();
        let bindings = vec![binding(Role::Planner, "a", &["b", "a", "c", "d", "e", "f"])];
        let chain = resolve_chain(Role::Planner, &bindings, Some("f"), &available);
        assert_eq!(names(&chain), vec!["a", "b", "c", "d"], "去环 + 最多 4 跳");
        assert!(chain.truncated, "应有截断标记");
    }

    #[test]
    fn self_reference_does_not_loop() {
        let available = vec!["a".into()];
        let bindings = vec![binding(Role::Planner, "a", &["a", "a"])];
        let chain = resolve_chain(Role::Planner, &bindings, Some("a"), &available);
        assert_eq!(names(&chain), vec!["a"]);
    }

    #[test]
    fn missing_or_disabled_profiles_are_skipped_and_reported() {
        let available = vec!["exec".into()];
        let bindings = vec![
            binding(Role::Executor, "exec", &[]),
            binding(Role::Planner, "ghost", &["exec"]),
        ];
        let chain = resolve_chain(Role::Planner, &bindings, None, &available);
        assert_eq!(names(&chain), vec!["exec"]);
        assert_eq!(chain.missing, vec!["ghost".to_string()]);
    }

    #[test]
    fn overrides_come_from_the_binding_that_named_the_profile() {
        let available = vec!["pro".into(), "exec".into()];
        let mut planner = binding(Role::Planner, "pro", &[]);
        planner.temperature = Some(0.0);
        planner.thinking = Some("high".into());
        let mut executor = binding(Role::Executor, "exec", &[]);
        executor.temperature = Some(0.3);
        let bindings = vec![planner, executor];

        let chain = resolve_chain(Role::Planner, &bindings, None, &available);
        assert_eq!(chain.targets[0].temperature, Some(0.0));
        assert_eq!(chain.targets[0].thinking.as_deref(), Some("high"));
        assert_eq!(chain.targets[1].temperature, Some(0.3));
    }

    #[test]
    fn validation_reports_missing_disabled_and_bad_parameters() {
        let profiles = vec![profile("ok", true), profile("off", false)];
        let mut bad = binding(Role::Planner, "ghost", &["also-ghost"]);
        bad.temperature = Some(5.0);
        bad.max_output = Some(10);
        let problems = validate_bindings(&[bad], &profiles);
        let fields: Vec<&str> = problems.iter().map(|p| p.field.as_str()).collect();
        assert!(fields.contains(&"roles.planner.profile"), "{fields:?}");
        assert!(fields.contains(&"roles.planner.temperature"), "{fields:?}");
        assert!(fields.contains(&"roles.planner.max_output"), "{fields:?}");
        assert!(fields.contains(&"roles.planner.fallbacks[0]"), "{fields:?}");

        let disabled = binding(Role::Compactor, "off", &[]);
        let problems = validate_bindings(&[disabled], &profiles);
        assert!(
            problems.iter().any(|p| p.message.contains("已停用")),
            "{problems:?}"
        );

        let good = binding(Role::Executor, "ok", &[]);
        assert!(validate_bindings(&[good], &profiles).is_empty());
    }

    #[test]
    fn thinking_is_rejected_for_capability_none_profile() {
        let mut caps_none = profile("no-think", true);
        caps_none.caps.thinking = Some("none".into());
        let mut binding = binding(Role::Planner, "no-think", &[]);
        binding.thinking = Some("high".into());
        let problems = validate_bindings(&[binding], &[caps_none]);
        assert!(
            problems.iter().any(|p| p.field == "roles.planner.thinking"),
            "{problems:?}"
        );
    }
}
