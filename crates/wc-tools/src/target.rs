//! 目标范围（target scope）：限制模型能访问的域名 / IP（域名、通配子域、IPv4 CIDR）。
//!
//! 只做**保守识别**：从工具参数里的 URL 与常见 host 字段（url/host/hostname/target/domain/address…）
//! 提取目标；Shell 命令里能识别出的 `http(s)://` URL 也会被提取。无法识别目标的参数不做限制
//! （仍受风险档、审批规则与硬拒规则约束）。

use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 命中范围外目标时的处理方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetScopeMode {
    /// 需要人工审批（默认）。
    #[default]
    Approval,
    /// 直接拒绝。
    Deny,
}

impl TargetScopeMode {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "approval" => Some(Self::Approval),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approval => "approval",
            Self::Deny => "deny",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TargetRule {
    Any,
    Exact(String),
    /// `*.example.com`：匹配 example.com 本身及其子域。
    WildcardSuffix(String),
    Cidr {
        base: u32,
        mask: u32,
    },
}

/// 解析后的目标范围。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TargetScope {
    rules: Vec<TargetRule>,
}

impl TargetScope {
    /// 空范围（不限制）。
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// 从 JSON 字符串数组严格解析（设置保存与门配置共用）。
    pub fn parse_json(text: &str) -> Result<Self, String> {
        if text.trim().is_empty() {
            return Ok(Self::empty());
        }
        let entries: Vec<String> = serde_json::from_str(text)
            .map_err(|error| format!("tools.target_scope 必须是 JSON 字符串数组: {error}"))?;
        Self::parse_entries(&entries)
    }

    pub fn parse_entries(entries: &[String]) -> Result<Self, String> {
        let mut rules: Vec<TargetRule> = Vec::new();
        for raw in entries {
            let entry = raw.trim().to_ascii_lowercase();
            if entry.is_empty() {
                return Err("target_scope 里不能有空条目".to_string());
            }
            let rule = if entry == "*" {
                TargetRule::Any
            } else if let Some((base, prefix)) = entry.split_once('/') {
                let base: Ipv4Addr = base.parse().map_err(|_| {
                    format!("target_scope 的 CIDR 非法：{raw}（目前只支持 IPv4 CIDR）")
                })?;
                let prefix: u32 = prefix
                    .parse()
                    .map_err(|_| format!("target_scope 的 CIDR 前缀非法：{raw}"))?;
                if prefix > 32 {
                    return Err(format!("target_scope 的 CIDR 前缀超出范围（0–32）：{raw}"));
                }
                let mask = if prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - prefix)
                };
                TargetRule::Cidr {
                    base: u32::from(base) & mask,
                    mask,
                }
            } else if let Some(suffix) = entry.strip_prefix("*.") {
                validate_host_pattern(suffix, raw)?;
                TargetRule::WildcardSuffix(suffix.to_string())
            } else {
                validate_host_pattern(&entry, raw)?;
                TargetRule::Exact(entry)
            };
            if !rules.contains(&rule) {
                rules.push(rule);
            }
        }
        Ok(Self { rules })
    }

    /// 目标 host 是否在范围内。
    pub fn allows_host(&self, host: &str) -> bool {
        let host = normalize_host(host);
        if host.is_empty() {
            return false;
        }
        self.rules.iter().any(|rule| match rule {
            TargetRule::Any => true,
            TargetRule::Exact(exact) => host == *exact,
            TargetRule::WildcardSuffix(suffix) => {
                host == *suffix || host.ends_with(&format!(".{suffix}"))
            }
            TargetRule::Cidr { base, mask } => host
                .parse::<Ipv4Addr>()
                .map(|ip| (u32::from(ip) & mask) == *base)
                .unwrap_or(false),
        })
    }

    /// 从工具参数里提取目标 host，返回不在范围内的目标（去重、按出现顺序）。
    pub fn out_of_scope(&self, args: &Value) -> Vec<String> {
        self.out_of_scope_with(args, true)
    }

    /// 按工具名提取（文件/提示类工具不扫描正文里的 URL，避免写文档带链接也被当成网络目标）。
    pub fn out_of_scope_for_tool(&self, tool: &str, args: &Value) -> Vec<String> {
        let scan_strings = !matches!(
            tool,
            "read" | "write" | "edit" | "grep" | "find" | "ls" | "ask_question"
        );
        self.out_of_scope_with(args, scan_strings)
    }

    fn out_of_scope_with(&self, args: &Value, scan_strings: bool) -> Vec<String> {
        if self.is_empty() {
            return Vec::new();
        }
        let mut targets: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for host in extract_targets_with(args, scan_strings) {
            if seen.insert(host.clone()) {
                targets.push(host);
            }
        }
        targets
            .into_iter()
            .filter(|host| !self.allows_host(host))
            .collect()
    }
}

fn validate_host_pattern(pattern: &str, raw: &str) -> Result<(), String> {
    if pattern.is_empty() {
        return Err(format!("target_scope 条目非法：{raw}"));
    }
    if pattern
        .chars()
        .any(|ch| !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_')))
    {
        return Err(format!(
            "target_scope 条目只支持 host / *.域名 / IPv4 CIDR：{raw}"
        ));
    }
    Ok(())
}

fn normalize_host(host: &str) -> String {
    let host = host.trim().trim_matches('"').to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    host.to_string()
}

/// 从参数 JSON 里提取 URL / host 字段里的目标 host。
pub fn extract_targets(args: &Value) -> Vec<String> {
    extract_targets_with(args, true)
}

fn extract_targets_with(args: &Value, scan_strings: bool) -> Vec<String> {
    let mut targets: Vec<String> = Vec::new();
    collect_targets(args, &mut targets, 0, scan_strings);
    targets
}

fn collect_targets(value: &Value, targets: &mut Vec<String>, depth: usize, scan_strings: bool) {
    if depth > 12 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                let key_lower = key.to_ascii_lowercase();
                if let Value::String(text) = item {
                    if matches!(
                        key_lower.as_str(),
                        "url" | "uri" | "endpoint" | "link" | "callback" | "webhook" | "base_url"
                    ) {
                        if let Some(host) = host_from_url(text) {
                            targets.push(host);
                        }
                    } else if matches!(
                        key_lower.as_str(),
                        "host" | "hostname" | "domain" | "target" | "address" | "ip"
                    ) && let Some(host) = host_from_field(text)
                    {
                        targets.push(host);
                    }
                }
                collect_targets(item, targets, depth + 1, scan_strings);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_targets(item, targets, depth + 1, scan_strings);
            }
        }
        Value::String(text) => {
            if !scan_strings {
                return;
            }
            let regex = url_regex();
            for found in regex.find_iter(text) {
                if let Some(host) = host_from_url(found.as_str()) {
                    targets.push(host);
                }
            }
        }
        Value::Number(_) | Value::Bool(_) | Value::Null => {}
    }
}

fn url_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r#"(?i)https?://[^\s"'<>]+"#).expect("valid url regex"))
}

fn host_from_url(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let url = reqwest::Url::parse(trimmed).ok()?;
    let host = url.host_str()?;
    let host = normalize_host(host);
    if host.is_empty() || host.contains('{') || host.contains('}') {
        return None;
    }
    Some(host)
}

fn host_from_field(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains("{{") {
        return None;
    }
    if trimmed.contains("://") {
        return host_from_url(trimmed);
    }
    let mut rest = trimmed.trim_start_matches("//");
    rest = rest
        .split(['/', '?', '#', ' ', '\t', '\r', '\n'])
        .next()
        .unwrap_or("");
    if rest.is_empty() {
        return None;
    }
    // 去端口：host:port / [ipv6]:port
    let without_port = if let Some(stripped) = rest.strip_prefix('[') {
        stripped.split(']').next().unwrap_or(stripped)
    } else if let Some((host, port)) = rest.rsplit_once(':')
        && !port.is_empty()
        && port.chars().all(|ch| ch.is_ascii_digit())
    {
        host
    } else {
        rest
    };
    let host = normalize_host(without_port);
    if host.is_empty()
        || host.contains('{')
        || host.contains('}')
        || host.contains('$')
        || host.contains('\\')
    {
        return None;
    }
    Some(host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_and_matches_hosts_wildcards_and_cidr() {
        let scope = TargetScope::parse_entries(&[
            "example.com".to_string(),
            "*.internal.test".to_string(),
            "10.0.0.0/8".to_string(),
            "*.internal.test".to_string(),
        ])
        .unwrap();
        assert!(scope.allows_host("example.com"));
        assert!(!scope.allows_host("api.example.com"));
        assert!(scope.allows_host("internal.test"));
        assert!(scope.allows_host("a.b.internal.test"));
        assert!(scope.allows_host("10.1.2.3"));
        assert!(!scope.allows_host("11.1.2.3"));
        assert!(!scope.allows_host("evil.com"));
        let any = TargetScope::parse_entries(&["*".to_string()]).unwrap();
        assert!(any.allows_host("anything"));
        assert!(TargetScope::parse_entries(&["http://example.com".to_string()]).is_err());
        assert!(TargetScope::parse_entries(&["10.0.0.0/33".to_string()]).is_err());
    }

    #[test]
    fn extracts_urls_and_host_fields_from_args() {
        let scope = TargetScope::parse_entries(&["example.com".to_string()]).unwrap();
        let mut out = scope.out_of_scope(&json!({
            "url": "https://api.evil.test/path?q=1",
            "host": "sub.example.com:8443",
            "command": "curl -s https://other.evil.test/x && echo ok",
            "nested": {"target": "192.168.1.5"},
            "safe": "no url here"
        }));
        out.sort();
        assert_eq!(
            out,
            vec![
                "192.168.1.5",
                "api.evil.test",
                "other.evil.test",
                "sub.example.com"
            ]
        );
        assert!(!scope.allows_host("sub.example.com"));
        assert!(
            TargetScope::parse_entries(&["*.example.com".to_string()])
                .unwrap()
                .allows_host("sub.example.com")
        );
        let in_scope = scope.out_of_scope(&json!({
            "url": "https://example.com/api",
            "command": "curl https://example.com/x"
        }));
        assert!(in_scope.is_empty());
        // 写文档/代码正文里的 URL 不当作网络目标（url/host 字段仍检查）
        assert!(
            scope
                .out_of_scope_for_tool(
                    "write",
                    &json!({ "path": "doc.md", "content": "see https://evil.test" })
                )
                .is_empty()
        );
        assert_eq!(
            scope.out_of_scope_for_tool("bash", &json!({ "command": "curl https://evil.test/x" })),
            vec!["evil.test"]
        );
        let json = TargetScope::parse_json("[]").unwrap();
        assert!(json.is_empty());
        assert!(TargetScope::parse_json("not json").is_err());
    }
}
