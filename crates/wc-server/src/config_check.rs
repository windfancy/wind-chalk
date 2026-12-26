//! 配置体检（0.2.0）：供 `/api/health` 与 `wind-chalk doctor` 复用。
//!
//! 只读检查，不修改任何配置：坏规则、非法目标范围、悬空角色绑定、关键角色未绑定、交叉阈值矛盾。
//! 每个问题形如 `{ level: "error"|"warning", key, message }`。

use std::collections::HashMap;

use serde_json::{Value, json};

use wc_core::ModelProfile;
use wc_core::roles::RoleBinding;

/// 检查当前运行时配置，返回问题列表（空 = 健康）。
pub fn config_issues(
    settings: &HashMap<String, Value>,
    profiles: &[ModelProfile],
    bindings: &[RoleBinding],
    active: Option<&str>,
) -> Vec<Value> {
    let mut issues: Vec<Value> = Vec::new();
    let mut push = |level: &str, key: &str, message: String| {
        issues.push(json!({ "level": level, "key": key, "message": message }));
    };

    // 1) JSON 字符串类安全设置：损坏会导致运行时 fail-closed，提前报出来。
    if let Some(Value::String(text)) = settings.get("tools.approval_rules")
        && let Err(message) = wc_tools::parse_rules_strict(text)
    {
        push("error", "tools.approval_rules", message);
    }
    if let Some(Value::String(text)) = settings.get("tools.deny_rules")
        && let Err(message) = wc_tools::parse_rules_strict(text)
    {
        push("error", "tools.deny_rules", message);
    }
    if let Some(Value::String(text)) = settings.get("tools.policies")
        && let Err(message) = wc_tools::parse_tool_policies_strict(text)
    {
        push("error", "tools.policies", message);
    }
    if let Some(Value::String(text)) = settings.get("tools.target_scope")
        && let Err(message) = wc_tools::TargetScope::parse_json(text)
    {
        push("error", "tools.target_scope", message);
    }
    if let Some(Value::String(text)) = settings.get("tools.disabled") {
        match serde_json::from_str::<Vec<String>>(text) {
            Ok(list) => {
                if list.iter().any(|name| name.trim().is_empty()) {
                    push("error", "tools.disabled", "工具名不能为空".to_string());
                }
            }
            Err(error) => push(
                "error",
                "tools.disabled",
                format!("必须是 JSON 字符串数组: {error}"),
            ),
        }
    }

    // 2) 压缩阈值交叉校验（DB 可能被旧版本或手工写入不一致值）。
    let percent = settings
        .get("context.compaction.percent")
        .and_then(Value::as_i64)
        .unwrap_or(80);
    let hard = settings
        .get("context.compaction.hard_trim_percent")
        .and_then(Value::as_i64)
        .unwrap_or(95);
    if percent > hard {
        push(
            "error",
            "context.compaction.percent",
            format!("percent({percent}) 不能大于 hard_trim_percent({hard})"),
        );
    }

    // 3) 角色绑定：引用了不存在/已停用的 profile。
    let available: Vec<&str> = profiles
        .iter()
        .filter(|profile| profile.enabled)
        .map(|profile| profile.name.as_str())
        .collect();
    for binding in bindings {
        if !available.contains(&binding.profile.as_str()) {
            push(
                "warning",
                &format!("roles.{}", binding.role.as_str()),
                format!("绑定的模型 profile 不存在或已停用: {}", binding.profile),
            );
        }
        for fallback in &binding.fallbacks {
            if !available.contains(&fallback.as_str()) {
                push(
                    "warning",
                    &format!("roles.{}", binding.role.as_str()),
                    format!("降级链里的模型 profile 不存在或已停用: {fallback}"),
                );
            }
        }
    }

    if !bindings
        .iter()
        .any(|binding| binding.role == wc_core::roles::Role::Approver)
    {
        push(
            "warning",
            "roles.approver",
            "未绑定 approver 角色：工具自动审批与 finding 自动审核不可用（将全部回落人工）"
                .to_string(),
        );
    }

    if active.unwrap_or("").trim().is_empty() && available.is_empty() {
        push(
            "warning",
            "model_profiles",
            "没有可用（已激活/启用）的模型 profile：会话发送消息会失败".to_string(),
        );
    }

    issues
}

#[cfg(test)]
mod tests {
    use super::*;
    use wc_core::roles::Role;

    fn profile(name: &str, enabled: bool) -> ModelProfile {
        serde_json::from_value(json!({
            "id": 1,
            "name": name,
            "protocol": "openai",
            "base_url": "https://api.example.com/v1",
            "model": "m",
            "enabled": enabled
        }))
        .unwrap()
    }

    fn binding(role: Role, profile: &str, fallbacks: &[&str]) -> RoleBinding {
        RoleBinding {
            role,
            profile: profile.to_string(),
            temperature: None,
            max_output: None,
            thinking: None,
            fallbacks: fallbacks.iter().map(|name| (*name).to_string()).collect(),
        }
    }

    fn healthy_map() -> HashMap<String, Value> {
        let mut settings = HashMap::new();
        settings.insert("tools.allow_risk".into(), json!("medium"));
        settings.insert("context.compaction.percent".into(), json!(80));
        settings.insert("context.compaction.hard_trim_percent".into(), json!(95));
        settings
    }

    #[test]
    fn healthy_config_has_no_issues() {
        let settings = healthy_map();
        let profiles = vec![profile("local", true)];
        let bindings = vec![
            binding(Role::Executor, "local", &[]),
            binding(Role::Approver, "local", &[]),
        ];
        let issues = config_issues(&settings, &profiles, &bindings, Some("local"));
        assert!(issues.is_empty(), "{issues:?}");
    }

    #[test]
    fn broken_json_settings_are_errors() {
        let mut settings = healthy_map();
        settings.insert("tools.approval_rules".into(), json!("{bad"));
        settings.insert("tools.deny_rules".into(), json!("not json"));
        settings.insert("tools.policies".into(), json!("{}"));
        settings.insert("tools.target_scope".into(), json!("[\"10.0.0.0/99\"]"));
        settings.insert("tools.disabled".into(), json!("{\"not\":\"array\"}"));
        let profiles = vec![profile("local", true)];
        let bindings = vec![
            binding(Role::Executor, "local", &[]),
            binding(Role::Approver, "local", &[]),
        ];
        let issues = config_issues(&settings, &profiles, &bindings, Some("local"));
        for key in [
            "tools.approval_rules",
            "tools.deny_rules",
            "tools.target_scope",
            "tools.disabled",
        ] {
            assert!(
                issues
                    .iter()
                    .any(|issue| issue["key"] == key && issue["level"] == "error"),
                "应报 {key} 错误: {issues:?}"
            );
        }
        assert!(
            !issues.iter().any(|issue| issue["key"] == "tools.policies"),
            "合法空策略不应报错: {issues:?}"
        );
    }

    #[test]
    fn compaction_threshold_conflict_is_error() {
        let mut settings = healthy_map();
        settings.insert("context.compaction.percent".into(), json!(96));
        let profiles = vec![profile("local", true)];
        let bindings = vec![
            binding(Role::Executor, "local", &[]),
            binding(Role::Approver, "local", &[]),
        ];
        let issues = config_issues(&settings, &profiles, &bindings, Some("local"));
        assert!(
            issues
                .iter()
                .any(|issue| issue["key"] == "context.compaction.percent"
                    && issue["level"] == "error"),
            "{issues:?}"
        );
    }

    #[test]
    fn dangling_bindings_and_missing_roles_warn() {
        let settings = healthy_map();
        let profiles = vec![profile("local", true), profile("old", false)];
        let bindings = vec![binding(Role::Executor, "old", &["ghost"])];
        let issues = config_issues(&settings, &profiles, &bindings, None);
        let keys: Vec<&str> = issues
            .iter()
            .filter_map(|issue| issue["key"].as_str())
            .collect();
        assert!(issues.iter().all(|issue| issue["level"] == "warning"));
        assert!(
            issues
                .iter()
                .filter(|issue| issue["key"] == "roles.executor")
                .count()
                >= 2,
            "主绑定与降级链都要报: {issues:?}"
        );
        assert!(keys.contains(&"roles.approver"), "{issues:?}");
        assert!(
            !keys.contains(&"model_profiles"),
            "有可用 profile 时不报: {issues:?}"
        );
    }

    #[test]
    fn no_usable_profile_warns() {
        let settings = healthy_map();
        let profiles = vec![profile("off", false)];
        let bindings = vec![binding(Role::Approver, "off", &[])];
        let issues = config_issues(&settings, &profiles, &bindings, None);
        assert!(
            issues.iter().any(|issue| issue["key"] == "model_profiles"),
            "{issues:?}"
        );
    }
}
