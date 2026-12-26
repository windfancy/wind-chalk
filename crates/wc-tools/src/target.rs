//! 目标范围（target scope）：限制模型能访问的目标 host / URL / 端口 / 路径前缀 / HTTP 方法。
//!
//! 支持条目（大小写不敏感，空格自动裁剪）：
//! - `host`、`*.example.com`、`10.0.0.0/8`、`*`（旧语法，行为不变）
//! - `example.com:8080`、`example.com/api/*`（限定端口或路径前缀）
//! - `https://example.com`、`https://example.com:8443/api`（限定 scheme、端口、路径）
//! - `GET,POST:https://example.com/api`（额外限定 HTTP 方法）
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

const SCHEMES: &[&str] = &["http", "https", "tcp", "udp", "dns", "tls"];
const METHODS: &[&str] = &["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

/// 一条范围规则上的细粒度约束；全空表示不限（兼容旧 host 规则）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ScopeConstraints {
    scheme: Option<String>,
    port: Option<u16>,
    path_prefix: Option<String>,
    methods: Vec<String>,
}

impl ScopeConstraints {
    fn allows(&self, endpoint: &TargetEndpoint) -> bool {
        if let Some(scheme) = &self.scheme
            && let Some(actual) = endpoint.scheme.as_deref()
            && scheme != actual
        {
            return false;
        }
        if let Some(port) = self.port
            && endpoint.port.or_else(|| endpoint.default_port()) != Some(port)
        {
            return false;
        }
        if let Some(prefix) = &self.path_prefix {
            let Some(path) = endpoint.path.as_deref() else {
                return false;
            };
            if path != prefix && !path.starts_with(&format!("{prefix}/")) {
                return false;
            }
        }
        if !self.methods.is_empty()
            && let Some(method) = endpoint.method.as_deref()
            && !self.methods.iter().any(|allowed| allowed == method)
        {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TargetRule {
    Any(ScopeConstraints),
    Exact {
        host: String,
        constraints: ScopeConstraints,
    },
    /// `*.example.com`：匹配 example.com 本身及其子域。
    WildcardSuffix {
        suffix: String,
        constraints: ScopeConstraints,
    },
    Cidr {
        base: u32,
        mask: u32,
        constraints: ScopeConstraints,
    },
}

impl TargetRule {
    fn matches_host(&self, host: &str) -> bool {
        match self {
            TargetRule::Any(_) => true,
            TargetRule::Exact { host: exact, .. } => host == *exact,
            TargetRule::WildcardSuffix { suffix, .. } => {
                host == *suffix || host.ends_with(&format!(".{suffix}"))
            }
            TargetRule::Cidr { base, mask, .. } => host
                .parse::<Ipv4Addr>()
                .map(|ip| (u32::from(ip) & mask) == *base)
                .unwrap_or(false),
        }
    }

    fn allows(&self, endpoint: &TargetEndpoint) -> bool {
        let host = normalize_host(&endpoint.host);
        if host.is_empty() {
            return false;
        }
        let constraints = match self {
            TargetRule::Any(c)
            | TargetRule::Exact { constraints: c, .. }
            | TargetRule::WildcardSuffix { constraints: c, .. }
            | TargetRule::Cidr { constraints: c, .. } => c,
        };
        self.matches_host(&host) && constraints.allows(endpoint)
    }
}

/// 从工具参数里提取出的一个目标端点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetEndpoint {
    pub scheme: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    pub path: Option<String>,
    pub method: Option<String>,
}

impl TargetEndpoint {
    fn default_port(&self) -> Option<u16> {
        match self.scheme.as_deref() {
            Some("http") => Some(80),
            Some("https") => Some(443),
            _ => None,
        }
    }

    /// 完整描述（用于因端口/路径/方法约束导致的越界提示）。
    pub fn describe(&self) -> String {
        let mut text = String::new();
        if let Some(method) = &self.method {
            text.push_str(method);
            text.push(' ');
        }
        if let Some(scheme) = &self.scheme {
            text.push_str(scheme);
            text.push_str("://");
        }
        text.push_str(&self.host);
        if let Some(port) = self.port {
            text.push(':');
            text.push_str(&port.to_string());
        }
        if let Some(path) = &self.path {
            text.push_str(path);
        }
        text
    }
}

/// 可在运行期热更新的共享目标范围（Gate 与所有 ToolEnv 共用同一实例）。
pub type SharedTargetScope = std::sync::Arc<std::sync::RwLock<TargetScope>>;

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
            let rule = parse_entry(raw)?;
            if !rules.contains(&rule) {
                rules.push(rule);
            }
        }
        Ok(Self { rules })
    }

    /// 目标 host 是否在范围内（只看 host 部分，兼容旧调用语义）。
    pub fn allows_host(&self, host: &str) -> bool {
        let host = normalize_host(host);
        if host.is_empty() {
            return false;
        }
        self.rules.iter().any(|rule| rule.matches_host(&host))
    }

    /// 网段（`base` 已按 `mask` 网络地址归零）是否与范围规则有交集。
    ///
    /// 用于「掩码资产」与目标范围的匹配：资产是网段时，只要范围里有落在该网段内的
    /// 单 IP 规则、或与之重叠的 CIDR 规则，就视为在授权范围内。
    pub fn allows_network(&self, base: u32, mask: u32) -> bool {
        self.rules.iter().any(|rule| match rule {
            TargetRule::Any(_) => true,
            TargetRule::Exact { host, .. } => host
                .parse::<Ipv4Addr>()
                .map(|ip| (u32::from(ip) & mask) == base)
                .unwrap_or(false),
            TargetRule::WildcardSuffix { .. } => false,
            TargetRule::Cidr {
                base: rule_base,
                mask: rule_mask,
                ..
            } => (rule_base & mask) == base || (base & rule_mask) == *rule_base,
        })
    }

    /// 目标端点是否完整满足范围规则（含 scheme / 端口 / 路径前缀 / 方法）。
    pub fn allows_endpoint(&self, endpoint: &TargetEndpoint) -> bool {
        self.rules.iter().any(|rule| rule.allows(endpoint))
    }

    /// 从工具参数里提取目标 host，返回不在范围内的目标（去重、按出现顺序）。
    pub fn out_of_scope(&self, args: &Value) -> Vec<String> {
        self.out_of_scope_with(args, true)
    }

    /// 按工具名提取（文件/提示类工具不扫描正文里的 URL，避免写文档带链接也被当成网络目标）。
    pub fn out_of_scope_for_tool(&self, tool: &str, args: &Value) -> Vec<String> {
        let scan_strings = !is_file_or_prompt_tool(tool);
        self.out_of_scope_with(args, scan_strings)
    }

    /// 与 [`Self::out_of_scope_for_tool`] 同口径，但约束导致的越界会返回带端口/路径/方法的完整描述。
    pub fn out_of_scope_endpoints_for_tool(&self, tool: &str, args: &Value) -> Vec<String> {
        let scan_strings = !is_file_or_prompt_tool(tool);
        if self.is_empty() {
            return Vec::new();
        }
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for endpoint in collect_endpoints(args, scan_strings) {
            if self.allows_endpoint(&endpoint) {
                continue;
            }
            let host_covered = self
                .rules
                .iter()
                .any(|rule| rule.matches_host(&endpoint.host));
            let label = if host_covered {
                endpoint.describe()
            } else {
                normalize_host(&endpoint.host)
            };
            if !label.is_empty() && seen.insert(label.clone()) {
                out.push(label);
            }
        }
        out
    }

    fn out_of_scope_with(&self, args: &Value, scan_strings: bool) -> Vec<String> {
        if self.is_empty() {
            return Vec::new();
        }
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for endpoint in collect_endpoints(args, scan_strings) {
            let host = normalize_host(&endpoint.host);
            if host.is_empty() || seen.contains(&host) {
                continue;
            }
            seen.insert(host.clone());
            if !self.allows_endpoint(&endpoint) {
                out.push(host);
            }
        }
        out
    }
}

/// 会话授权键用的目标标识：首个 URL/host 端点的 `scheme://host:port`（无端点返回 None）。
///
/// 让网络类工具的 AllowSession 只授权“该工具 + 该目标”，不扩成整个工具的全局放行。
pub fn scope_identity(args: &Value) -> Option<String> {
    let endpoint = collect_endpoints(args, true).into_iter().next()?;
    let host = endpoint.host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let scheme = endpoint
        .scheme
        .clone()
        .unwrap_or_else(|| "tcp".to_string())
        .to_ascii_lowercase();
    let port = endpoint
        .port
        .or_else(|| endpoint.default_port())
        .unwrap_or(0);
    let base_path = endpoint
        .path
        .as_deref()
        .map(|path| path.trim_end_matches('/').to_string())
        .unwrap_or_default();
    Some(format!("{scheme}://{host}:{port}{base_path}"))
}

fn is_file_or_prompt_tool(tool: &str) -> bool {
    matches!(
        tool,
        "read" | "write" | "edit" | "grep" | "find" | "ls" | "ask_question"
    )
}

fn parse_entry(raw: &str) -> Result<TargetRule, String> {
    let entry = raw.trim().to_ascii_lowercase();
    if entry.is_empty() {
        return Err("target_scope 里不能有空条目".to_string());
    }
    let (methods, rest) = split_methods(&entry);
    let base_constraints = ScopeConstraints {
        methods,
        ..ScopeConstraints::default()
    };

    if rest == "*" {
        return Ok(TargetRule::Any(base_constraints));
    }

    // CIDR 优先于路径解析（10.0.0.0/8 含 '/'）；可选 `:port` 后缀（10.0.0.0/8:8080）。
    if let Some((base, suffix)) = rest.split_once('/')
        && let Ok(ip) = base.parse::<Ipv4Addr>()
    {
        let (prefix_text, port_text) = match suffix.split_once(':') {
            Some((prefix, port)) => (prefix, Some(port)),
            None => (suffix, None),
        };
        let prefix: u32 = prefix_text
            .parse()
            .map_err(|_| format!("target_scope 的 CIDR 非法（CIDR 后不能带路径）：{raw}"))?;
        if prefix > 32 {
            return Err(format!("target_scope 的 CIDR 前缀超出范围（0–32）：{raw}"));
        }
        let mask = if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - prefix)
        };
        let mut constraints = base_constraints;
        if let Some(port_text) = port_text {
            let port: u16 = port_text
                .parse()
                .map_err(|_| format!("target_scope 的 CIDR 端口非法：{raw}"))?;
            if port == 0 {
                return Err(format!("target_scope 的端口必须大于 0：{raw}"));
            }
            constraints.port = Some(port);
        }
        return Ok(TargetRule::Cidr {
            base: u32::from(ip) & mask,
            mask,
            constraints,
        });
    }

    if let Some((scheme, after)) = rest.split_once("://") {
        if !SCHEMES.contains(&scheme) {
            return Err(format!(
                "target_scope 的 URL scheme 只支持 {}：{raw}",
                SCHEMES.join(" / ")
            ));
        }
        let (authority, path) = match after.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (after, None),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(format!("target_scope 的 URL 非法：{raw}"));
        }
        let (host, port) = split_host_port(authority, raw)?;
        let default_port = match scheme {
            "http" => Some(80),
            "https" => Some(443),
            _ => None,
        };
        let constraints = ScopeConstraints {
            scheme: Some(scheme.to_string()),
            port: port.or(default_port),
            path_prefix: normalize_path_prefix(path),
            methods: base_constraints.methods,
        };
        return build_host_rule(&host, constraints, raw);
    }

    let (hostport, path) = match rest.split_once('/') {
        Some((h, p)) => (h, Some(p)),
        None => (rest, None),
    };
    let (host, port) = split_host_port(hostport, raw)?;
    let constraints = ScopeConstraints {
        port,
        path_prefix: normalize_path_prefix(path),
        methods: base_constraints.methods,
        ..ScopeConstraints::default()
    };
    build_host_rule(&host, constraints, raw)
}

/// 剥离 `GET,POST:` 形式的方法前缀；不会误伤 `example.com:8080` 或 `https://...`。
fn split_methods(entry: &str) -> (Vec<String>, &str) {
    let Some((head, tail)) = entry.split_once(':') else {
        return (Vec::new(), entry);
    };
    if head.is_empty() || tail.is_empty() {
        return (Vec::new(), entry);
    }
    let parts: Vec<&str> = head.split(',').collect();
    if parts.is_empty()
        || !parts
            .iter()
            .all(|part| METHODS.contains(&part.to_ascii_uppercase().as_str()))
    {
        return (Vec::new(), entry);
    }
    let mut methods: Vec<String> = parts.iter().map(|part| part.to_ascii_uppercase()).collect();
    methods.sort();
    methods.dedup();
    (methods, tail)
}

fn split_host_port(authority: &str, raw: &str) -> Result<(String, Option<u16>), String> {
    let (host, port_text) = if let Some(inner) = authority.strip_prefix('[') {
        let Some((host, tail)) = inner.split_once(']') else {
            return Err(format!("target_scope 的 IPv6 主机非法：{raw}"));
        };
        let port = tail.strip_prefix(':').unwrap_or("");
        (host, port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        (host, port)
    } else {
        (authority, "")
    };
    let port = if port_text.is_empty() {
        None
    } else {
        let port: u16 = port_text
            .parse()
            .map_err(|_| format!("target_scope 的端口非法：{raw}"))?;
        if port == 0 {
            return Err(format!("target_scope 的端口必须大于 0：{raw}"));
        }
        Some(port)
    };
    Ok((host.to_string(), port))
}

fn normalize_path_prefix(path: Option<&str>) -> Option<String> {
    let cleaned = path?
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('*')
        .trim_end_matches('/');
    if cleaned.is_empty() {
        None
    } else if cleaned.starts_with('/') {
        Some(cleaned.to_string())
    } else {
        Some(format!("/{cleaned}"))
    }
}

fn build_host_rule(
    host: &str,
    constraints: ScopeConstraints,
    raw: &str,
) -> Result<TargetRule, String> {
    if let Some(suffix) = host.strip_prefix("*.") {
        validate_host_pattern(suffix, raw)?;
        return Ok(TargetRule::WildcardSuffix {
            suffix: suffix.to_string(),
            constraints,
        });
    }
    validate_host_pattern(host, raw)?;
    Ok(TargetRule::Exact {
        host: host.to_string(),
        constraints,
    })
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
            "target_scope 条目只支持 host / *.域名 / IPv4 CIDR / URL / 端口 / 路径 / HTTP 方法：{raw}"
        ));
    }
    Ok(())
}

fn normalize_host(host: &str) -> String {
    let host = host.trim().trim_matches('"').to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    host.to_string()
}

/// 从参数 JSON 里提取目标 host。
pub fn extract_targets(args: &Value) -> Vec<String> {
    collect_endpoints(args, true)
        .into_iter()
        .map(|endpoint| normalize_host(&endpoint.host))
        .collect()
}

fn collect_endpoints(args: &Value, scan_strings: bool) -> Vec<TargetEndpoint> {
    let mut targets: Vec<TargetEndpoint> = Vec::new();
    collect_endpoints_recursive(args, &mut targets, 0, scan_strings);
    targets
}

fn collect_endpoints_recursive(
    value: &Value,
    targets: &mut Vec<TargetEndpoint>,
    depth: usize,
    scan_strings: bool,
) {
    if depth > 12 {
        return;
    }
    match value {
        Value::Object(map) => {
            let method = map
                .get("method")
                .and_then(|value| value.as_str())
                .map(|text| text.trim().to_ascii_uppercase())
                .filter(|text| METHODS.contains(&text.as_str()));
            let explicit_port = map
                .get("port")
                .and_then(|value| value.as_i64())
                .filter(|port| (1..=65535).contains(port))
                .map(|port| port as u16);
            for (key, item) in map {
                let key_lower = key.to_ascii_lowercase();
                if let Value::String(text) = item {
                    let mut endpoint = if matches!(
                        key_lower.as_str(),
                        "url" | "uri" | "endpoint" | "link" | "callback" | "webhook" | "base_url"
                        | "baseline_url"
                    ) {
                        endpoint_from_url(text)
                    } else if matches!(
                        key_lower.as_str(),
                        "host" | "hostname" | "domain" | "target" | "address" | "ip"
                    ) {
                        endpoint_from_field(text)
                    } else {
                        None
                    };
                    if let Some(endpoint) = &mut endpoint {
                        if endpoint.method.is_none() {
                            endpoint.method = method.clone();
                        }
                        if endpoint.port.is_none() {
                            endpoint.port = explicit_port;
                        }
                        targets.push(endpoint.clone());
                        continue; // 已按字段语义提取，避免再被字符串 URL 正则重复提取
                    }
                }
                collect_endpoints_recursive(item, targets, depth + 1, scan_strings);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_endpoints_recursive(item, targets, depth + 1, scan_strings);
            }
        }
        Value::String(text) => {
            if !scan_strings {
                return;
            }
            let regex = url_regex();
            for found in regex.find_iter(text) {
                if let Some(endpoint) = endpoint_from_url(found.as_str()) {
                    targets.push(endpoint);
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

fn endpoint_from_url(text: &str) -> Option<TargetEndpoint> {
    let trimmed = text.trim();
    let url = reqwest::Url::parse(trimmed).ok()?;
    let host = normalize_host(url.host_str()?);
    if host.is_empty() || host.contains('{') || host.contains('}') {
        return None;
    }
    let scheme = match url.scheme() {
        "http" | "https" => Some(url.scheme().to_string()),
        _ => None,
    };
    let path = url.path();
    let path = if path.is_empty() || path == "/" {
        None
    } else {
        Some(path.to_string())
    };
    Some(TargetEndpoint {
        scheme,
        host,
        port: url.port(),
        path,
        method: None,
    })
}

fn endpoint_from_field(text: &str) -> Option<TargetEndpoint> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains("{{") {
        return None;
    }
    if trimmed.contains("://") {
        return endpoint_from_url(trimmed);
    }
    let mut rest = trimmed.trim_start_matches("//");
    let path = match rest.find(['/', '?', '#', ' ', '\t', '\r', '\n']) {
        Some(index) if rest[index..].starts_with('/') => {
            let tail = &rest[index..];
            let path = tail
                .split(['?', '#', ' ', '\t', '\r', '\n'])
                .next()
                .unwrap_or("")
                .to_string();
            rest = &rest[..index];
            if path.is_empty() || path == "/" {
                None
            } else {
                Some(path)
            }
        }
        Some(index) => {
            rest = &rest[..index];
            None
        }
        None => None,
    };
    if rest.is_empty() {
        return None;
    }
    // 去端口：host:port / [ipv6]:port
    let (host, port) = if let Some(stripped) = rest.strip_prefix('[') {
        let host = stripped.split(']').next().unwrap_or(stripped);
        let port = stripped
            .split_once(']')
            .and_then(|(_, tail)| tail.strip_prefix(':'))
            .and_then(|port| port.parse::<u16>().ok());
        (host, port)
    } else if let Some((host, port)) = rest.rsplit_once(':')
        && !port.is_empty()
        && port.chars().all(|ch| ch.is_ascii_digit())
    {
        (host, port.parse::<u16>().ok())
    } else {
        (rest, None)
    };
    let host = normalize_host(host);
    if host.is_empty()
        || host.contains('{')
        || host.contains('}')
        || host.contains('$')
        || host.contains('\\')
    {
        return None;
    }
    Some(TargetEndpoint {
        scheme: None,
        host,
        port,
        path,
        method: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn network_overlap_matches_host_and_cidr_rules() {
        let host_scope = TargetScope::parse_entries(&["192.168.1.16".to_string()]).unwrap();
        let mask24 = wc_core::net::mask_for(24);
        let base_192 = u32::from("192.168.1.0".parse::<Ipv4Addr>().unwrap());
        assert!(
            host_scope.allows_network(base_192, mask24),
            "网段 192.168.1.0/24 包含范围单 IP 192.168.1.16，应视为范围内"
        );
        let other = u32::from("192.168.2.0".parse::<Ipv4Addr>().unwrap());
        assert!(!host_scope.allows_network(other, mask24));

        let cidr_scope = TargetScope::parse_entries(&["10.0.0.0/8".to_string()]).unwrap();
        // 更具体的 /16 在 /8 内
        assert!(cidr_scope.allows_network(
            u32::from("10.1.0.0".parse::<Ipv4Addr>().unwrap()),
            wc_core::net::mask_for(16)
        ));
        // 更宽的 /16 覆盖 10.0.0.0/8 的起点 → 也相交（10.0.0.0/8 落在 10.0.0.0/16 内）
        assert!(cidr_scope.allows_network(
            u32::from("10.0.0.0".parse::<Ipv4Addr>().unwrap()),
            wc_core::net::mask_for(16)
        ));
        // 不相交网段 → false
        assert!(!cidr_scope.allows_network(
            u32::from("11.0.0.0".parse::<Ipv4Addr>().unwrap()),
            wc_core::net::mask_for(16)
        ));

        let any = TargetScope::parse_entries(&["*".to_string()]).unwrap();
        assert!(any.allows_network(base_192, mask24));
        let empty = TargetScope::empty();
        assert!(!empty.allows_network(base_192, mask24));
    }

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
        assert!(
            TargetScope::parse_entries(&["https://example.com".to_string()])
                .unwrap()
                .allows_host("example.com")
        );
        assert!(TargetScope::parse_entries(&["ftp://example.com".to_string()]).is_err());
        assert!(TargetScope::parse_entries(&["10.0.0.0/33".to_string()]).is_err());
        assert!(TargetScope::parse_entries(&["10.0.0.0/8/api".to_string()]).is_err());
    }

    #[test]
    fn constrains_scheme_port_path_and_method() {
        let scope = TargetScope::parse_entries(&[
            "https://example.com:8443/api/*".to_string(),
            "GET,POST:internal.test/admin".to_string(),
            "10.0.0.0/8:8080".to_string(),
        ])
        .unwrap();
        let ep = |scheme: Option<&str>,
                  host: &str,
                  port: Option<u16>,
                  path: Option<&str>,
                  method: Option<&str>| {
            TargetEndpoint {
                scheme: scheme.map(str::to_string),
                host: host.into(),
                port,
                path: path.map(str::to_string),
                method: method.map(str::to_string),
            }
        };
        assert!(scope.allows_endpoint(&ep(
            Some("https"),
            "example.com",
            Some(8443),
            Some("/api/v1"),
            Some("GET")
        )));
        assert!(scope.allows_endpoint(&ep(
            Some("https"),
            "example.com",
            Some(8443),
            Some("/api"),
            None
        )));
        assert!(!scope.allows_endpoint(&ep(
            Some("http"),
            "example.com",
            Some(8443),
            Some("/api/v1"),
            None
        )));
        assert!(!scope.allows_endpoint(&ep(
            Some("https"),
            "example.com",
            Some(443),
            Some("/api/v1"),
            None
        )));
        assert!(!scope.allows_endpoint(&ep(
            Some("https"),
            "example.com",
            Some(8443),
            Some("/other"),
            None
        )));
        assert!(scope.allows_endpoint(&ep(
            Some("https"),
            "internal.test",
            Some(443),
            Some("/admin/panel"),
            Some("POST")
        )));
        assert!(!scope.allows_endpoint(&ep(
            Some("https"),
            "internal.test",
            Some(443),
            Some("/admin/panel"),
            Some("DELETE")
        )));
        assert!(!scope.allows_endpoint(&ep(
            Some("https"),
            "internal.test",
            Some(443),
            Some("/public"),
            Some("GET")
        )));
        assert!(scope.allows_endpoint(&ep(None, "10.1.2.3", Some(8080), None, None)));
        assert!(!scope.allows_endpoint(&ep(None, "10.1.2.3", Some(80), None, None)));
        // allows_host 只看 host，兼容旧调用
        assert!(scope.allows_host("10.1.2.3"));
    }

    #[test]
    fn gate_reports_precise_endpoint_when_constrained() {
        let scope = TargetScope::parse_entries(&["example.com:8443".to_string()]).unwrap();
        let outside = scope.out_of_scope_endpoints_for_tool(
            "http_fetch",
            &json!({"url": "https://example.com:9090/api", "method": "POST"}),
        );
        assert_eq!(outside, vec!["POST https://example.com:9090/api"]);

        let host_only = TargetScope::parse_entries(&["example.com".to_string()]).unwrap();
        assert_eq!(
            host_only.out_of_scope_endpoints_for_tool(
                "bash",
                &json!({"command": "echo https://evil.test/x"})
            ),
            vec!["evil.test"]
        );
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
