//! P1 低干扰测绘与匹配工具：DNS / TLS 证书 / 爬取 / API 发现 / Web 指纹 / CVE 匹配。

use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};

use crate::net::{self, dns, tls};
use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::scope::ToolContext;
use crate::target::{TargetEndpoint, TargetScope};

const MAX_PAGES: usize = 30;
const MAX_LINKS: usize = 200;
const MAX_BODY_CHARS: usize = 12_000;

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn bad_args(message: impl Into<String>) -> ToolOutcome {
    ToolOutcome::failed(wc_core::ErrorCode::ToolArgs, message)
}

pub(crate) fn check_host_scope(
    host: &str,
    port: Option<u16>,
    scope: Option<&TargetScope>,
) -> Result<(), String> {
    let Some(scope) = scope.filter(|scope| !scope.is_empty()) else {
        return Ok(());
    };
    let endpoint = TargetEndpoint {
        scheme: None,
        host: host.to_ascii_lowercase(),
        port,
        path: None,
        method: None,
    };
    if scope.allows_endpoint(&endpoint) {
        Ok(())
    } else {
        Err(format!("目标不在授权范围内: {}", endpoint.describe()))
    }
}

// ---------------------------------------------------------------- dns_resolve

pub struct DnsResolveTool;

#[async_trait]
impl Tool for DnsResolveTool {
    fn name(&self) -> &str {
        "dns_resolve"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "dns_resolve".into(),
            description: "自研 DNS 查询（A/AAAA/CNAME/MX/NS/TXT/SOA），支持自定义 resolver，逐项校验授权范围。".into(),
            parameters: schema(
                json!({
                    "domain": { "type": "string", "description": "要查询的域名" },
                    "qtypes": { "type": "array", "items": {"type": "string"}, "description": "记录类型数组，默认 A/AAAA/CNAME" },
                    "resolver": { "type": "string", "description": "可选：DNS 服务器 host:port，默认系统 1.1.1.1:53" }
                }),
                &["domain"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(domain) = args.get("domain").and_then(Value::as_str) else {
            return bad_args("缺少参数 domain");
        };
        let domain = domain.trim().trim_end_matches('.');
        if domain.is_empty() || domain.contains(' ') {
            return bad_args("domain 非法");
        }
        let scope = net::scope_from_env(ctx.env.as_deref());
        if let Err(error) = check_host_scope(domain, None, scope.as_ref()) {
            return ToolOutcome::failed(wc_core::ErrorCode::ScopeViolation, error);
        }
        let types: Vec<String> = args
            .get("qtypes")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_ascii_uppercase)
                    .collect()
            })
            .unwrap_or_else(|| vec!["A".into(), "AAAA".into(), "CNAME".into()]);
        let cfg = crate::sec_tools::core::net_config_of(ctx);
        let resolver = args
            .get("resolver")
            .and_then(Value::as_str)
            .unwrap_or(&cfg.dns_resolver);
        let timeout = ctx.timeout.min(Duration::from_secs(5));
        let mut records = Vec::new();
        let mut errors = Vec::new();
        for qtype in types {
            let Some(code) = dns::qtype_code(&qtype) else {
                errors.push(json!({"qtype": qtype, "error": "不支持的记录类型"}));
                continue;
            };
            match dns::resolve(domain, code, resolver, timeout, &ctx.cancel).await {
                Ok(mut found) => records.append(&mut found),
                Err(error) => errors.push(json!({"qtype": qtype, "error": error})),
            }
        }
        ToolOutcome::ok(
            json!({
                "domain": domain,
                "resolver": resolver,
                "records": records,
                "errors": errors,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- cert_inspect

pub struct CertInspectTool;

#[async_trait]
impl Tool for CertInspectTool {
    fn name(&self) -> &str {
        "cert_inspect"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "cert_inspect".into(),
            description:
                "自研 TLS 握手获取证书链，解析 Subject/Issuer/有效期/SAN/签名算法与 SHA-256 指纹。"
                    .into(),
            parameters: schema(
                json!({
                    "host": { "type": "string" },
                    "port": { "type": "integer", "description": "默认 443" }
                }),
                &["host"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(host) = args.get("host").and_then(Value::as_str) else {
            return bad_args("缺少参数 host");
        };
        let port = args
            .get("port")
            .and_then(Value::as_u64)
            .unwrap_or(443)
            .min(65535) as u16;
        let scope = net::scope_from_env(ctx.env.as_deref());
        if let Err(error) = check_host_scope(host, Some(port), scope.as_ref()) {
            return ToolOutcome::failed(wc_core::ErrorCode::ScopeViolation, error);
        }
        let timeout = ctx.timeout.min(Duration::from_secs(8));
        match tls::fetch_chain(host, port, timeout, &ctx.cancel).await {
            Ok(chain) => ToolOutcome::ok(
                json!({"host": host, "port": port, "chain_length": chain.len(), "certificates": chain})
                    .to_string(),
            ),
            Err(error) => ToolOutcome::failed(wc_core::ErrorCode::Internal, error),
        }
    }
}

// ---------------------------------------------------------------- crawl

fn extract_links(html: &str, base_url: &str) -> Vec<String> {
    let Ok(base) = reqwest::Url::parse(base_url) else {
        return Vec::new();
    };
    let Ok(regex) = Regex::new(r#"(?i)(?:href|src)\s*=\s*["']([^"']+)["']"#) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for capture in regex.captures_iter(html) {
        let Some(raw) = capture.get(1).map(|m| m.as_str()) else {
            continue;
        };
        if raw.starts_with('#')
            || raw.starts_with("javascript:")
            || raw.starts_with("mailto:")
            || raw.starts_with("data:")
        {
            continue;
        }
        if let Ok(joined) = base.join(raw) {
            let scheme = joined.scheme();
            if scheme == "http" || scheme == "https" {
                let mut clean = joined.clone();
                clean.set_fragment(None);
                out.push(clean.to_string());
            }
        }
    }
    out
}

pub struct CrawlTool;

#[async_trait]
impl Tool for CrawlTool {
    fn name(&self) -> &str {
        "crawl"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "crawl".into(),
            description: "在授权范围内爬取页面链接与标题（限深度与页数，逐跳校验范围）。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "起始 URL" },
                    "max_pages": { "type": "integer", "description": "最多访问页数，默认 10，上限 30" },
                    "max_depth": { "type": "integer", "description": "最大深度，默认 2，上限 5" }
                }),
                &["url"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(start) = args.get("url").and_then(Value::as_str) else {
            return bad_args("缺少参数 url");
        };
        let max_pages = args
            .get("max_pages")
            .and_then(Value::as_u64)
            .unwrap_or(10)
            .min(MAX_PAGES as u64) as usize;
        let max_depth = args
            .get("max_depth")
            .and_then(Value::as_u64)
            .unwrap_or(2)
            .min(5) as usize;
        let cfg = crate::sec_tools::core::net_config_of(ctx);
        let scope = net::scope_from_env(ctx.env.as_deref());
        if let Err(error) = net::ensure_in_scope(start, scope.as_ref()) {
            return ToolOutcome::failed(wc_core::ErrorCode::ScopeViolation, error);
        }
        let title_regex = Regex::new(r"(?is)<title[^>]*>(.*?)</title>").expect("valid title regex");
        let mut visited: HashSet<String> = HashSet::new();
        let mut queue: Vec<(String, usize)> = vec![(start.to_string(), 0)];
        let mut pages = Vec::new();
        let mut errors = Vec::new();
        while let Some((url, depth)) = queue.first().cloned() {
            if visited.contains(&url) || pages.len() >= max_pages {
                queue.remove(0);
                continue;
            }
            queue.remove(0);
            visited.insert(url.clone());
            match net::http_request("GET", &url, &[], None, &cfg, &ctx.cancel, scope.as_ref()).await
            {
                Ok(response) => {
                    let text = response.body_text();
                    let title = title_regex
                        .captures(&text)
                        .and_then(|cap| cap.get(1))
                        .map(|m| m.as_str().trim().chars().take(200).collect::<String>());
                    let links = if depth < max_depth {
                        extract_links(&text, &response.final_url)
                    } else {
                        Vec::new()
                    };
                    for link in links {
                        if !visited.contains(&link) && queue.len() < MAX_LINKS {
                            queue.push((link, depth + 1));
                        }
                    }
                    pages.push(json!({
                        "url": response.final_url,
                        "status": response.status,
                        "title": title,
                        "bytes": response.body.len(),
                        "body_preview": text.chars().take(2000).collect::<String>(),
                    }));
                }
                Err(error) => errors.push(json!({"url": url, "error": error})),
            }
        }
        ToolOutcome::ok(
            json!({"pages": pages, "discovered": queue.len(), "errors": errors}).to_string(),
        )
    }
}

// ---------------------------------------------------------------- api_discover

const API_PROBES: &[&str] = &[
    "/openapi.json",
    "/swagger.json",
    "/swagger/v1/swagger.json",
    "/v3/api-docs",
    "/api-docs",
    "/api/v1/openapi.json",
    "/graphql",
    "/robots.txt",
    "/sitemap.xml",
    "/.well-known/security.txt",
];

pub struct ApiDiscoverTool;

#[async_trait]
impl Tool for ApiDiscoverTool {
    fn name(&self) -> &str {
        "api_discover"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "api_discover".into(),
            description:
                "探测 OpenAPI/Swagger/GraphQL/robots/sitemap 等 API 线索，返回命中路径与内容摘要。"
                    .into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "目标根 URL（如 https://example.com）" },
                    "paths": { "type": "array", "items": {"type": "string"}, "description": "可选：自定义探测路径（覆盖默认列表）" }
                }),
                &["url"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(url) = args.get("url").and_then(Value::as_str) else {
            return bad_args("缺少参数 url");
        };
        let Ok(base) = reqwest::Url::parse(url) else {
            return bad_args("url 非法");
        };
        let cfg = crate::sec_tools::core::net_config_of(ctx);
        let scope = net::scope_from_env(ctx.env.as_deref());
        let paths: Vec<String> = args
            .get("paths")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_else(|| API_PROBES.iter().map(|path| path.to_string()).collect());
        let mut hits = Vec::new();
        for path in paths {
            let Ok(target) = base.join(&path) else {
                continue;
            };
            let target_url = target.to_string();
            if let Err(error) = net::ensure_in_scope(&target_url, scope.as_ref()) {
                hits.push(json!({"path": path, "error": error}));
                continue;
            }
            if let Ok(response) = net::http_request(
                "GET",
                &target_url,
                &[],
                None,
                &cfg,
                &ctx.cancel,
                scope.as_ref(),
            )
            .await
                && (200..300).contains(&response.status)
            {
                let text = response.body_text();
                let hint =
                    if path.contains("graphql") && text.to_ascii_lowercase().contains("__schema") {
                        "graphql_introspection"
                    } else if path.contains("openapi")
                        || path.contains("swagger")
                        || path.contains("api-docs")
                    {
                        "openapi_spec"
                    } else {
                        "document"
                    };
                hits.push(json!({
                    "path": path,
                    "status": response.status,
                    "kind": hint,
                    "bytes": response.body.len(),
                    "preview": text.chars().take(MAX_BODY_CHARS).collect::<String>(),
                }));
            }
        }
        ToolOutcome::ok(json!({"base": url, "hits": hits}).to_string())
    }
}

// ---------------------------------------------------------------- web_fingerprint

/// 内置通用技术栈签名（工具层数据，可由 `signatures_path` 指向的 JSON 覆盖）。
const DEFAULT_SIGNATURES: &[(&str, &str, &str)] = &[
    ("nginx", "header:server", "(?i)nginx"),
    ("Apache", "header:server", "(?i)apache"),
    ("IIS", "header:server", "(?i)iis"),
    ("Tomcat", "header:server", "(?i)tomcat"),
    ("cloudflare", "header:server", "(?i)cloudflare"),
    ("PHP", "header:x-powered-by", "(?i)php"),
    ("ASP.NET", "header:x-powered-by", "(?i)asp\\.net"),
    ("Express", "header:x-powered-by", "(?i)express"),
    ("WordPress", "body", "(?i)wp-content|wordpress"),
    ("Drupal", "body", "(?i)drupal\\.js|sites/default/files"),
    ("Joomla", "body", "(?i)joomla"),
    ("React", "body", "(?i)react(-dom)?\\.min\\.js|__react"),
    ("Next.js", "body", "(?i)__next|/_next/static/"),
    ("Vue", "body", "(?i)vue\\.min\\.js|__vue__"),
    ("jQuery", "body", "(?i)jquery[.-]?\\d"),
    (
        "Spring Boot",
        "body",
        "(?i)whitelabel error page|spring-boot",
    ),
    ("Swagger UI", "body", "(?i)swagger-ui"),
];

pub struct WebFingerprintTool;

#[async_trait]
impl Tool for WebFingerprintTool {
    fn name(&self) -> &str {
        "web_fingerprint"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_fingerprint".into(),
            description:
                "根据响应头与正文识别 Web 框架/CMS/组件及版本，输出可交给 cve_match 的组件清单。"
                    .into(),
            parameters: schema(
                json!({
                    "url": { "type": "string" },
                    "signatures_path": { "type": "string", "description": "可选：自定义签名 JSON 路径（相对 workdir）" }
                }),
                &["url"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(url) = args.get("url").and_then(Value::as_str) else {
            return bad_args("缺少参数 url");
        };
        let cfg = crate::sec_tools::core::net_config_of(ctx);
        let scope = net::scope_from_env(ctx.env.as_deref());
        let response =
            match net::http_request("GET", url, &[], None, &cfg, &ctx.cancel, scope.as_ref()).await
            {
                Ok(response) => response,
                Err(error) => return ToolOutcome::failed(wc_core::ErrorCode::Internal, error),
            };
        let body = response.body_text();
        let mut signatures: Vec<(String, String, String)> = DEFAULT_SIGNATURES
            .iter()
            .map(|(name, location, pattern)| {
                (name.to_string(), location.to_string(), pattern.to_string())
            })
            .collect();
        if let Some(path) = args.get("signatures_path").and_then(Value::as_str) {
            let resolved = match crate::scope::resolve_in_scope(ctx, path) {
                Ok(path) => path,
                Err(error) => {
                    return ToolOutcome::failed(
                        wc_core::ErrorCode::ScopeViolation,
                        error.to_string(),
                    );
                }
            };
            let text = match tokio::fs::read_to_string(&resolved).await {
                Ok(text) => text,
                Err(error) => {
                    return ToolOutcome::failed(wc_core::ErrorCode::Internal, error.to_string());
                }
            };
            let parsed: Vec<(String, String, String)> = match serde_json::from_str(&text) {
                Ok(parsed) => parsed,
                Err(error) => {
                    return bad_args(format!(
                        "签名文件格式应为 [[name, location, regex], ...]: {error}"
                    ));
                }
            };
            signatures = parsed;
        }
        let version_regex = Regex::new(r"(\d+\.\d+(?:\.\d+)?)").expect("valid version regex");
        let mut components = Vec::new();
        for (name, location, pattern) in signatures {
            let Ok(regex) = Regex::new(&pattern) else {
                continue;
            };
            let target = if let Some(header) = location.strip_prefix("header:") {
                response.header(header).unwrap_or("").to_string()
            } else if location == "body" {
                body.clone()
            } else {
                continue;
            };
            if let Some(capture) = regex.find(&target) {
                let version = version_regex
                    .find(&target[..capture.end().min(target.len())])
                    .map(|m| m.as_str().to_string());
                components.push(json!({
                    "name": name,
                    "version": version,
                    "matched": capture.as_str().chars().take(120).collect::<String>(),
                }));
            }
        }
        ToolOutcome::ok(
            json!({
                "url": response.final_url,
                "status": response.status,
                "components": components,
                "headers": response.headers,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- cve_match

#[derive(Debug, serde::Deserialize)]
struct OsvEntry {
    id: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    affected: Vec<OsvAffected>,
    #[serde(default)]
    database_specific: Option<Value>,
}

#[derive(Debug, serde::Deserialize)]
struct OsvAffected {
    package: OsvPackage,
    #[serde(default)]
    ranges: Vec<OsvRange>,
}

#[derive(Debug, serde::Deserialize)]
struct OsvPackage {
    name: String,
    #[serde(default)]
    ecosystem: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct OsvRange {
    #[serde(default)]
    events: Vec<OsvEvent>,
}

#[derive(Debug, serde::Deserialize)]
struct OsvEvent {
    #[serde(default)]
    introduced: Option<String>,
    #[serde(default)]
    fixed: Option<String>,
}

fn version_tuple(text: &str) -> Vec<u64> {
    text.split(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .flat_map(|part| part.split('.'))
        .filter_map(|num| num.parse::<u64>().ok())
        .collect()
}

fn version_in_range(version: &str, events: &[OsvEvent]) -> bool {
    let v = version_tuple(version);
    if v.is_empty() {
        return false;
    }
    let mut matched = false;
    for event in events {
        if let Some(introduced) = &event.introduced {
            let start = version_tuple(introduced);
            if !start.is_empty() && v >= start {
                matched = true;
            }
        }
        if let Some(fixed) = &event.fixed {
            let end = version_tuple(fixed);
            if !end.is_empty() && v >= end {
                matched = false;
            }
        }
    }
    matched
}

pub struct CveMatchTool;

#[async_trait]
impl Tool for CveMatchTool {
    fn name(&self) -> &str {
        "cve_match"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "cve_match".into(),
            description: "用组件名与版本匹配本地离线 OSV/CVE 索引（不联网、不硬编码漏洞库）。"
                .into(),
            parameters: schema(
                json!({
                    "components": { "type": "array", "items": {"type": "object"}, "description": "[{name, version?}]" },
                    "index_path": { "type": "string", "description": "可选：索引 JSON 路径（默认 workdir/cve_index.json 或 osv.json）" }
                }),
                &["components"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(components) = args.get("components").and_then(Value::as_array) else {
            return bad_args("缺少参数 components");
        };
        let index_file = args
            .get("index_path")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| "cve_index.json".to_string());
        let resolved = match crate::scope::resolve_in_scope(ctx, &index_file) {
            Ok(path) => path,
            Err(error) => {
                if args.get("index_path").is_some() {
                    return ToolOutcome::failed(
                        wc_core::ErrorCode::ScopeViolation,
                        error.to_string(),
                    );
                }
                match crate::scope::resolve_in_scope(ctx, "osv.json") {
                    Ok(path) => path,
                    Err(_) => {
                        return ToolOutcome::ok(
                            json!({"note": "未找到离线 CVE/OSV 索引（放置 cve_index.json 或 osv.json 到工作目录，或传 index_path）", "matches": []})
                                .to_string(),
                        );
                    }
                }
            }
        };
        let text = match tokio::fs::read_to_string(&resolved).await {
            Ok(text) => text,
            Err(error) => {
                return ToolOutcome::ok(
                    json!({"note": format!("无法读取离线索引: {error}"), "matches": []})
                        .to_string(),
                );
            }
        };
        let entries: Vec<OsvEntry> = match serde_json::from_str(&text) {
            Ok(entries) => entries,
            Err(error) => return bad_args(format!("OSV 索引格式非法（需为条目数组）: {error}")),
        };
        let mut matches = Vec::new();
        for component in components {
            let name = component
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let version = component
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if name.is_empty() {
                continue;
            }
            for entry in &entries {
                for affected in &entry.affected {
                    if !affected.package.name.to_ascii_lowercase().contains(&name) {
                        continue;
                    }
                    let vulnerable = if version.is_empty() {
                        true
                    } else {
                        affected
                            .ranges
                            .iter()
                            .any(|range| version_in_range(version, &range.events))
                    };
                    if vulnerable {
                        matches.push(json!({
                            "id": entry.id,
                            "aliases": entry.aliases,
                            "summary": entry.summary,
                            "package": affected.package.name,
                            "ecosystem": affected.package.ecosystem,
                            "severity": entry.database_specific.as_ref().and_then(|v| v.get("severity")),
                        }));
                    }
                }
            }
        }
        let unique: BTreeSet<String> = matches
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        ToolOutcome::ok(
            json!({"index": resolved.to_string_lossy(), "count": matches.len(), "unique_ids": unique.len(), "matches": matches})
                .to_string(),
        )
    }
}

pub fn all_p1_tools() -> Vec<std::sync::Arc<dyn Tool>> {
    vec![
        std::sync::Arc::new(DnsResolveTool),
        std::sync::Arc::new(CertInspectTool),
        std::sync::Arc::new(CrawlTool),
        std::sync::Arc::new(ApiDiscoverTool),
        std::sync::Arc::new(WebFingerprintTool),
        std::sync::Arc::new(CveMatchTool),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_links_filters_unsafe_and_resolves_relative() {
        let html = r##"<a href="/a">A</a><a href="javascript:alert(1)">X</a><script src="https://cdn.test/x.js"></script><a href="#top">T</a>"##;
        let links = extract_links(html, "https://example.com/dir/page");
        assert!(links.contains(&"https://example.com/a".to_string()));
        assert!(links.contains(&"https://cdn.test/x.js".to_string()));
        assert_eq!(links.len(), 2);
    }

    #[test]
    fn version_range_matches_osv_events() {
        let events = vec![
            OsvEvent {
                introduced: Some("1.0.0".into()),
                fixed: None,
            },
            OsvEvent {
                introduced: None,
                fixed: Some("2.1.0".into()),
            },
        ];
        assert!(version_in_range("1.9.0", &events));
        assert!(!version_in_range("2.1.0", &events));
        assert!(!version_in_range("0.9.0", &events));
    }

    #[tokio::test]
    async fn dns_resolve_rejects_out_of_scope_domain() {
        let scope = TargetScope::parse_entries(&["example.com".to_string()]).unwrap();
        assert!(check_host_scope("evil.test", None, Some(&scope)).is_err());
        assert!(check_host_scope("sub.example.com", None, Some(&scope)).is_err());
        assert!(check_host_scope("example.com", None, Some(&scope)).is_ok());
    }
}
