//! P2 主动探测与审计工具：端口 / 服务指纹 / 子域 / RDAP / 端点 / 安全头 / TLS / 越权差分 / 请求重放。

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::net::{self, comparator, dns, tls};
use crate::rate::TokenBucket;
use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::scope::ToolContext;
use crate::target::{TargetEndpoint, TargetScope};

const MAX_SCAN_TARGETS: usize = 1024;
/// `port_scan` 允许的最大端口数：单个目标时支持 1–65535 全端口。
const MAX_SCAN_PORTS: usize = 65_535;
/// 单次 `port_scan` 的最大探测组合数（目标数 × 端口数），避免超大矩阵卡死任务队列。
const MAX_SCAN_PROBES: usize = 2_000_000;
/// 非全端口工具（存活/ UDP 探测）沿用的保守端口上限，避免一次展开数千端口。
pub(crate) const LIMITED_PORT_SCAN_PORTS: usize = 1024;
const BODY_PREVIEW: usize = 2000;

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

pub(crate) fn scope_of(ctx: &ToolContext) -> Option<TargetScope> {
    net::scope_from_env(ctx.env.as_deref())
}

pub(crate) fn check_endpoint(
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

/// 解析端口列表/范围（支持 `1-65535` 全端口，总端口数上限由 `max_ports` 决定）。
pub(crate) fn parse_port_spec_limited(text: &str, max_ports: usize) -> Result<Vec<u16>, String> {
    let mut ports = BTreeSet::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start, end)) = part.split_once('-') {
            let start: u16 = start
                .parse()
                .map_err(|_| format!("端口范围非法（应为 1–65535）: {part}"))?;
            let end: u16 = end
                .parse()
                .map_err(|_| format!("端口范围非法（应为 1–65535）: {part}"))?;
            if start == 0 || end < start {
                return Err(format!(
                    "端口范围非法（起点需 ≥1 且不大于终点）: {part}"
                ));
            }
            for port in start..=end {
                ports.insert(port);
            }
        } else {
            let port: u16 = part
                .parse()
                .map_err(|_| format!("端口非法（应为 1–65535）: {part}"))?;
            if port == 0 {
                return Err("端口必须大于 0".into());
            }
            ports.insert(port);
        }
        if ports.len() > max_ports {
            return Err(format!(
                "端口数量超出上限：最多 {max_ports} 个端口（当前写法 {part} 已超出）"
            ));
        }
    }
    if ports.is_empty() {
        return Err(format!("端口列表为空（需 1–{max_ports} 个端口）"));
    }
    Ok(ports.into_iter().collect())
}

/// 通用端口解析：上限为 [`MAX_SCAN_PORTS`]（支持 `1-65535` 全端口）。
pub(crate) fn parse_port_spec(text: &str) -> Result<Vec<u16>, String> {
    parse_port_spec_limited(text, MAX_SCAN_PORTS)
}

pub(crate) fn expand_targets(spec: &str) -> Result<Vec<String>, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("target 不能为空".into());
    }
    if let Some((base, prefix)) = spec.split_once('/')
        && let Ok(ip) = base.parse::<Ipv4Addr>()
    {
        let prefix: u32 = prefix.parse().map_err(|_| format!("CIDR 非法: {spec}"))?;
        if prefix > 32 {
            return Err(format!("CIDR 前缀超出范围: {spec}"));
        }
        let mask = if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - prefix)
        };
        let network = u32::from(ip) & mask;
        let size = (1u64 << (32 - prefix)) as usize;
        if size > MAX_SCAN_TARGETS {
            return Err(format!(
                "CIDR 展开超过 {MAX_SCAN_TARGETS} 个地址，请缩小范围"
            ));
        }
        return Ok((0..size)
            .map(|offset| IpAddr::V4(Ipv4Addr::from(network + offset as u32)).to_string())
            .collect());
    }
    Ok(vec![spec.to_string()])
}

/// BlackRock 式确定性端口置换（算法思路移植自 `cli-masscan/src/prng/mod.rs`）。
fn shuffled_ports(ports: Vec<u16>, seed: u64) -> Vec<u16> {
    let mut out = ports;
    let mut state = seed ^ 0x9E3779B97F4A7C15;
    for i in (1..out.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let j = (state as usize) % (i + 1);
        out.swap(i, j);
    }
    out
}

// ---------------------------------------------------------------- port_scan

pub struct PortScanTool;

#[async_trait]
impl Tool for PortScanTool {
    fn name(&self) -> &str {
        "port_scan"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "port_scan".into(),
            description: "纯 Rust TCP connect 端口探测（支持 CIDR、1-65535 全端口范围、随机化与令牌桶限速），逐个校验授权范围。".into(),
            parameters: schema(
                json!({
                    "target": { "type": "string", "description": "单 IP/主机名或 IPv4 CIDR" },
                    "ports": { "type": "string", "description": "端口列表/范围，如 22,80,443、1-1024 或 1-65535 全端口（最多 65535 个端口）" },
                    "rate": { "type": "integer", "description": "每秒探测数上限；缺省时小端口集 100/秒、超过 1024 个端口自动 5000/秒，最大 50000" },
                    "concurrency": { "type": "integer", "description": "并发上限，默认 128，最大 512" },
                    "timeout_ms": { "type": "integer", "description": "单次 connect 超时毫秒，默认 800" }
                }),
                &["target", "ports"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(target) = args.get("target").and_then(Value::as_str) else {
            return bad_args("缺少参数 target");
        };
        let Some(port_spec) = args.get("ports").and_then(Value::as_str) else {
            return bad_args("缺少参数 ports");
        };
        let targets = match expand_targets(target) {
            Ok(targets) => targets,
            Err(error) => return bad_args(error),
        };
        let ports = match parse_port_spec(port_spec) {
            Ok(ports) => ports,
            Err(error) => return bad_args(error),
        };
        let scope = scope_of(ctx);
        for host in &targets {
            if let Err(error) = check_endpoint(host, None, scope.as_ref()) {
                return ToolOutcome::failed(wc_core::ErrorCode::ScopeViolation, error);
            }
        }
        // 目标 × 端口组合上限：防止一次全端口 × 大网段把任务队列撑爆。
        let probes = targets.len().saturating_mul(ports.len());
        if probes > MAX_SCAN_PROBES {
            return bad_args(format!(
                "探测组合过大：{} 个目标 × {} 个端口 = {probes}，最多 {MAX_SCAN_PROBES}；请缩小网段或端口范围",
                targets.len(),
                ports.len()
            ));
        }
        // 缺省速率随端口规模自适应：小端口集保留 100/秒，超过 1024 个端口放宽到 5000/秒
        // （全端口 65535 在 100/秒下要 10 分钟以上，模型会因此放弃内置工具改去写脚本）。
        let default_rate = if ports.len() > LIMITED_PORT_SCAN_PORTS {
            5000
        } else {
            100
        };
        let rate = args
            .get("rate")
            .and_then(Value::as_u64)
            .unwrap_or(default_rate)
            .clamp(1, 50_000) as f64;
        let concurrency = args
            .get("concurrency")
            .and_then(Value::as_u64)
            .unwrap_or(128)
            .clamp(1, 512) as usize;
        let timeout = Duration::from_millis(
            args.get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(800)
                .clamp(50, 10_000),
        );
        let bucket = std::sync::Arc::new(tokio::sync::Mutex::new(TokenBucket::new(
            rate,
            rate.max(1.0),
        )));
        let seed = wc_core::clock::now_ms();
        let jobs: Vec<(String, u16)> = targets
            .iter()
            .flat_map(|host| {
                shuffled_ports(ports.clone(), seed)
                    .into_iter()
                    .map(move |port| (host.clone(), port))
            })
            .collect();
        let mut open = Vec::new();
        let mut errors = 0usize;
        let mut stream = futures_util::stream::iter(jobs)
            .map(|(host, port)| {
                let cancel = ctx.cancel.clone();
                let bucket = bucket.clone();
                async move {
                    let wait = {
                        let mut guard = bucket.lock().await;
                        guard.acquire(std::time::Instant::now())
                    };
                    if let Some(wait) = wait {
                        tokio::select! {
                            _ = cancel.cancelled() => return None,
                            _ = tokio::time::sleep(wait.min(Duration::from_secs(1))) => {}
                        }
                    }
                    let target = format!("{host}:{port}");
                    let result = tokio::select! {
                        _ = cancel.cancelled() => None,
                        connect = tokio::time::timeout(timeout, TcpStream::connect(&target)) => {
                            match connect {
                                Ok(Ok(_)) => Some(Ok((host, port))),
                                Ok(Err(_)) => Some(Err(())),
                                Err(_) => Some(Err(())),
                            }
                        }
                    };
                    result
                }
            })
            .buffer_unordered(concurrency);
        while let Some(item) = stream.next().await {
            match item {
                Some(Ok((host, port))) => {
                    open.push(json!({"host": host, "port": port, "state": "open"}))
                }
                Some(Err(())) => errors += 1,
                None => return ToolOutcome::cancelled(),
            }
        }
        open.sort_by_key(|item| {
            (
                item.get("host")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                item.get("port").and_then(Value::as_u64).unwrap_or(0),
            )
        });
        ToolOutcome::ok(
            json!({"targets": targets.len(), "ports_checked": ports.len(), "open": open, "closed_or_filtered": errors})
                .to_string(),
        )
    }
}

// ---------------------------------------------------------------- service_fingerprint

const PROBE_PORTS: &[u16] = &[
    21, 22, 25, 80, 110, 143, 443, 3306, 3389, 5432, 6379, 8080, 8443, 11211, 27017,
];

async fn banner_probe(host: &str, port: u16, timeout: Duration) -> String {
    let target = format!("{host}:{port}");
    let Some(mut stream) = tokio::time::timeout(timeout, TcpStream::connect(&target))
        .await
        .ok()
        .and_then(|r| r.ok())
    else {
        return String::new();
    };
    let _ = stream.set_nodelay(true);
    let request = match port {
        80 | 8080 | 8000 | 8888 => b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n".to_vec(),
        6379 => b"INFO\r\n".to_vec(),
        11211 => b"version\r\n".to_vec(),
        443 | 8443 => return String::new(), // TLS 走 cert_inspect
        _ => Vec::new(),
    };
    if !request.is_empty() {
        let _ = stream.write_all(&request).await;
    }
    let mut buf = [0u8; 1024];
    let read = tokio::time::timeout(timeout, stream.read(&mut buf))
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(0);
    String::from_utf8_lossy(&buf[..read])
        .chars()
        .take(300)
        .collect::<String>()
        .trim()
        .to_string()
}

fn classify_banner(banner: &str, port: u16) -> Option<&'static str> {
    let lower = banner.to_ascii_lowercase();
    if lower.contains("ssh-") {
        return Some("SSH");
    }
    if lower.contains("http/") || lower.contains("server:") {
        return Some("HTTP");
    }
    if lower.contains("220 ") && lower.contains("ftp") {
        return Some("FTP");
    }
    if lower.contains("220 ") && lower.contains("smtp") {
        return Some("SMTP");
    }
    if lower.contains("+ok") {
        return Some("POP3");
    }
    if lower.contains("* ok") {
        return Some("IMAP");
    }
    if lower.contains("mysql") || lower.contains("mariadb") {
        return Some("MySQL");
    }
    if lower.contains("redis_version") {
        return Some("Redis");
    }
    if lower.contains("smb") {
        return Some("SMB");
    }
    if lower.contains("rdp") || port == 3389 {
        return Some("RDP");
    }
    if lower.contains("postgres") {
        return Some("PostgreSQL");
    }
    if lower.contains("mongodb") {
        return Some("MongoDB");
    }
    if lower.contains("memcached") {
        return Some("Memcached");
    }
    None
}

pub struct ServiceFingerprintTool;

#[async_trait]
impl Tool for ServiceFingerprintTool {
    fn name(&self) -> &str {
        "service_fingerprint"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "service_fingerprint".into(),
            description: "只读协议 greeting 探针（SSH/FTP/SMTP/HTTP/MySQL/Redis 等），识别服务类型与版本，不执行登录。".into(),
            parameters: schema(
                json!({
                    "host": { "type": "string" },
                    "ports": { "type": "array", "items": {"type": "integer"}, "description": "可选：默认常见服务端口" },
                    "timeout_ms": { "type": "integer", "description": "默认 800" }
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
        let ports: Vec<u16> = args
            .get("ports")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_u64)
                    .filter(|port| *port > 0 && *port <= 65535)
                    .map(|port| port as u16)
                    .collect()
            })
            .unwrap_or_else(|| PROBE_PORTS.to_vec());
        if ports.is_empty() || ports.len() > 128 {
            return bad_args("ports 需为 1–128 个");
        }
        let scope = scope_of(ctx);
        for port in &ports {
            if let Err(error) = check_endpoint(host, Some(*port), scope.as_ref()) {
                return ToolOutcome::failed(wc_core::ErrorCode::ScopeViolation, error);
            }
        }
        let timeout = Duration::from_millis(
            args.get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(800)
                .clamp(50, 5000),
        );
        let mut services = Vec::new();
        for port in ports {
            let banner = banner_probe(host, port, timeout).await;
            if !banner.is_empty() {
                services.push(json!({
                    "host": host,
                    "port": port,
                    "service": classify_banner(&banner, port),
                    "banner": banner,
                }));
            }
            if (port == 443 || port == 8443)
                && let Ok(chain) = tls::fetch_chain(host, port, timeout, &ctx.cancel).await
            {
                services.push(json!({
                    "host": host,
                    "port": port,
                    "service": "TLS",
                    "subject": chain.first().map(|cert| &cert.subject),
                    "sans": chain.first().map(|cert| &cert.sans),
                }));
            }
        }
        ToolOutcome::ok(json!({"host": host, "services": services}).to_string())
    }
}

// ---------------------------------------------------------------- subdomain_enumerate

const SUBDOMAIN_WORDLIST: &[&str] = &[
    "www", "api", "mail", "admin", "dev", "test", "staging", "prod", "portal", "app", "cdn",
    "static", "assets", "auth", "sso", "login", "vpn", "ftp", "ssh", "git", "docs", "wiki", "blog",
    "shop", "db", "mysql", "redis", "mq", "oauth", "callback",
];

pub struct SubdomainEnumerateTool;

#[async_trait]
impl Tool for SubdomainEnumerateTool {
    fn name(&self) -> &str {
        "subdomain_enumerate"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "subdomain_enumerate".into(),
            description:
                "被动证书透明度（crt.sh）+ 主动 DNS 字典枚举子域，结果按授权范围过滤并去重。".into(),
            parameters: schema(
                json!({
                    "domain": { "type": "string" },
                    "sources": { "type": "array", "items": {"type": "string"}, "description": "ct / dns，默认二者" },
                    "wordlist": { "type": "array", "items": {"type": "string"}, "description": "可选：自定义子域前缀" },
                    "resolver": { "type": "string", "description": "可选：DNS 服务器 host:port" },
                    "limit": { "type": "integer", "description": "最多返回数量，默认 100" }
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
        let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
        let scope = scope_of(ctx);
        if let Err(error) = check_endpoint(&domain, None, scope.as_ref()) {
            return ToolOutcome::failed(wc_core::ErrorCode::ScopeViolation, error);
        }
        let sources: Vec<String> = args
            .get("sources")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_ascii_lowercase)
                    .collect()
            })
            .unwrap_or_else(|| vec!["ct".into(), "dns".into()]);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .min(500) as usize;
        let mut found: BTreeSet<String> = BTreeSet::new();
        let mut errors = Vec::new();
        let cfg = crate::sec_tools::core::net_config_of(ctx);
        let resolver = args
            .get("resolver")
            .and_then(Value::as_str)
            .unwrap_or(&cfg.dns_resolver);

        if sources.iter().any(|source| source == "ct") {
            let url = cfg.ct_template.replace("{domain}", &domain);
            if url.is_empty() {
                errors.push("被动 CT 源未配置（tools.osint_sources.ct）".to_string());
            } else if let Ok(response) =
                net::http_request("GET", &url, &[], None, &cfg, &ctx.cancel, None).await
                && (200..300).contains(&response.status)
            {
                if let Ok(entries) = serde_json::from_slice::<Vec<Value>>(&response.body) {
                    for entry in entries {
                        if let Some(names) = entry.get("name_value").and_then(Value::as_str) {
                            for name in names.lines() {
                                let name =
                                    name.trim().trim_start_matches("*.").to_ascii_lowercase();
                                if name.ends_with(&format!(".{domain}"))
                                    && check_endpoint(&name, None, scope.as_ref()).is_ok()
                                {
                                    found.insert(name);
                                }
                            }
                        }
                    }
                }
            } else {
                errors.push("被动 CT 源不可用".to_string());
            }
        }

        if sources.iter().any(|source| source == "dns") {
            let words: Vec<String> = args
                .get("wordlist")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_else(|| {
                    SUBDOMAIN_WORDLIST
                        .iter()
                        .map(|word| word.to_string())
                        .collect()
                });
            let timeout = ctx.timeout.min(Duration::from_secs(3));
            let scope_ref = scope.as_ref();
            let mut stream = futures_util::stream::iter(words.into_iter().take(200))
                .map(|word| {
                    let domain = domain.clone();
                    let resolver = resolver.to_string();
                    let cancel = ctx.cancel.clone();
                    async move {
                        let candidate = format!("{word}.{domain}");
                        if check_endpoint(&candidate, None, scope_ref).is_err() {
                            return None;
                        }
                        match dns::resolve(&candidate, 1, &resolver, timeout, &cancel).await {
                            Ok(records) if !records.is_empty() => Some(candidate),
                            _ => None,
                        }
                    }
                })
                .buffer_unordered(16);
            while let Some(item) = stream.next().await {
                if let Some(name) = item {
                    found.insert(name);
                    if found.len() >= limit {
                        break;
                    }
                }
            }
        }
        let list: Vec<String> = found.into_iter().take(limit).collect();
        ToolOutcome::ok(
            json!({"domain": domain, "count": list.len(), "subdomains": list, "errors": errors})
                .to_string(),
        )
    }
}

// ---------------------------------------------------------------- whois_asn

pub struct WhoisAsnTool;

#[async_trait]
impl Tool for WhoisAsnTool {
    fn name(&self) -> &str {
        "whois_asn"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "whois_asn".into(),
            description:
                "通过 RDAP 查询域名/IP 归属、注册商与网段信息（只读取公开 RDAP，校验授权范围）。"
                    .into(),
            parameters: schema(
                json!({
                    "target": { "type": "string", "description": "域名或 IP 地址" }
                }),
                &["target"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(target) = args.get("target").and_then(Value::as_str) else {
            return bad_args("缺少参数 target");
        };
        let target = target.trim().to_ascii_lowercase();
        let scope = scope_of(ctx);
        if let Err(error) = check_endpoint(&target, None, scope.as_ref()) {
            return ToolOutcome::failed(wc_core::ErrorCode::ScopeViolation, error);
        }
        let kind = if target.parse::<IpAddr>().is_ok() {
            "ip"
        } else {
            "domain"
        };
        let cfg = crate::sec_tools::core::net_config_of(ctx);
        let url = cfg
            .rdap_template
            .replace("{kind}", kind)
            .replace("{target}", &target);
        if url.is_empty() {
            return bad_args("RDAP 数据源未配置（tools.osint_sources.rdap）");
        }
        let response =
            match net::http_request("GET", &url, &[], None, &cfg, &ctx.cancel, None).await {
                Ok(response) => response,
                Err(error) => return ToolOutcome::failed(wc_core::ErrorCode::Internal, error),
            };
        if !(200..300).contains(&response.status) {
            return ToolOutcome::failed(
                wc_core::ErrorCode::Internal,
                format!("RDAP 查询返回 HTTP {}", response.status),
            );
        }
        let parsed: Value = match serde_json::from_slice(&response.body) {
            Ok(value) => value,
            Err(error) => {
                return ToolOutcome::failed(
                    wc_core::ErrorCode::Internal,
                    format!("RDAP 响应解析失败: {error}"),
                );
            }
        };
        let entities = parsed
            .get("entities")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        item.get("handle")
                            .or_else(|| item.get("ldhName"))
                            .and_then(Value::as_str)
                    })
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let cidrs = parsed
            .get("cidr0_cidrs")
            .or_else(|| parsed.get("startAddress"))
            .cloned()
            .unwrap_or(Value::Null);
        ToolOutcome::ok(
            json!({
                "target": target,
                "kind": kind,
                "handle": parsed.get("handle"),
                "name": parsed.get("name"),
                "entities": entities,
                "events": parsed.get("events"),
                "cidrs": cidrs,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- endpoint_probe

const ENDPOINT_WORDLIST: &[&str] = &[
    "/",
    "/admin",
    "/administrator",
    "/login",
    "/api",
    "/api/v1",
    "/robots.txt",
    "/sitemap.xml",
    "/.env",
    "/.git/config",
    "/config.json",
    "/backup.sql",
    "/backup.zip",
    "/phpinfo.php",
    "/test.php",
    "/swagger-ui.html",
    "/actuator/env",
    "/debug",
];

pub struct EndpointProbeTool;

#[async_trait]
impl Tool for EndpointProbeTool {
    fn name(&self) -> &str {
        "endpoint_probe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "endpoint_probe".into(),
            description: "路径字典探测（可接基线差分排除动态页面），逐条校验授权范围。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "目标根 URL" },
                    "paths": { "type": "array", "items": {"type": "string"}, "description": "可选：自定义路径" },
                    "status_filter": { "type": "string", "description": "如 200,204,301,302,403,500" },
                    "baseline_url": { "type": "string", "description": "可选：差分基线 URL" }
                }),
                &["url"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(url) = args.get("url").and_then(Value::as_str) else {
            return bad_args("缺少参数 url");
        };
        let Ok(base) = reqwest::Url::parse(url) else {
            return bad_args("url 非法");
        };
        let scope = scope_of(ctx);
        let cfg = crate::sec_tools::core::net_config_of(ctx);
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
            .unwrap_or_else(|| {
                ENDPOINT_WORDLIST
                    .iter()
                    .map(|item| item.to_string())
                    .collect()
            });
        let status_filter: BTreeSet<u16> = args
            .get("status_filter")
            .and_then(Value::as_str)
            .map(|text| {
                text.split(',')
                    .filter_map(|part| part.trim().parse::<u16>().ok())
                    .collect()
            })
            .unwrap_or_else(|| [200, 204, 301, 302, 403, 401, 500].into_iter().collect());
        let baseline = if let Some(baseline_url) = args.get("baseline_url").and_then(Value::as_str)
        {
            net::http_request(
                "GET",
                baseline_url,
                &[],
                None,
                &cfg,
                &ctx.cancel,
                scope.as_ref(),
            )
            .await
            .ok()
            .map(|response| response.body_text())
        } else {
            None
        };
        let mut hits = Vec::new();
        for path in paths.iter().take(200) {
            let Ok(target) = base.join(path) else {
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
                && status_filter.contains(&response.status)
            {
                let text = response.body_text();
                let similarity = baseline
                    .as_ref()
                    .map(|b| comparator::compare(b, &text).similarity);
                if similarity.is_some_and(|score| score > 0.98) {
                    continue; // 与基线几乎一致，视为动态统一响应
                }
                hits.push(json!({
                    "path": path,
                    "status": response.status,
                    "bytes": response.body.len(),
                    "similarity_to_baseline": similarity,
                    "preview": text.chars().take(BODY_PREVIEW).collect::<String>(),
                }));
            }
        }
        ToolOutcome::ok(json!({"base": url, "hits": hits}).to_string())
    }
}

// ---------------------------------------------------------------- header_audit

pub struct HeaderAuditTool;

#[async_trait]
impl Tool for HeaderAuditTool {
    fn name(&self) -> &str {
        "header_audit"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "header_audit".into(),
            description:
                "审计 HTTP 安全响应头（HSTS/CSP/XFO/CTO/Referrer-Policy/CORS）与信息泄露头。".into(),
            parameters: schema(json!({"url": {"type": "string"}}), &["url"]),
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
        let scope = scope_of(ctx);
        let response =
            match net::http_request("GET", url, &[], None, &cfg, &ctx.cancel, scope.as_ref()).await
            {
                Ok(response) => response,
                Err(error) => return ToolOutcome::failed(wc_core::ErrorCode::Internal, error),
            };
        let headers: std::collections::BTreeMap<String, String> = response
            .headers
            .iter()
            .map(|(key, value)| (key.to_ascii_lowercase(), value.clone()))
            .collect();
        let required = [
            "strict-transport-security",
            "content-security-policy",
            "x-content-type-options",
            "x-frame-options",
            "referrer-policy",
            "permissions-policy",
        ];
        let mut findings = Vec::new();
        for header in required {
            if !headers.contains_key(header) {
                findings.push(json!({"header": header, "severity": "info", "issue": "缺失"}));
            }
        }
        if let Some(acao) = headers.get("access-control-allow-origin")
            && acao == "*"
        {
            findings.push(json!({"header": "access-control-allow-origin", "severity": "medium", "issue": "通配 CORS 允许任意来源"}));
        }
        for leak in ["server", "x-powered-by", "x-aspnet-version"] {
            if let Some(value) = headers.get(leak) {
                findings.push(json!({"header": leak, "severity": "low", "issue": "暴露技术栈信息", "value": value}));
            }
        }
        ToolOutcome::ok(
            json!({"url": response.final_url, "status": response.status, "headers": headers, "findings": findings})
                .to_string(),
        )
    }
}

// ---------------------------------------------------------------- tls_audit

pub struct TlsAuditTool;

#[async_trait]
impl Tool for TlsAuditTool {
    fn name(&self) -> &str {
        "tls_audit"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "tls_audit".into(),
            description: "基于证书链审计过期/自签/弱签名算法与 SAN 覆盖情况。".into(),
            parameters: schema(
                json!({"host": {"type": "string"}, "port": {"type": "integer", "description": "默认 443"}}),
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
        let scope = scope_of(ctx);
        if let Err(error) = check_endpoint(host, Some(port), scope.as_ref()) {
            return ToolOutcome::failed(wc_core::ErrorCode::ScopeViolation, error);
        }
        let timeout = ctx.timeout.min(Duration::from_secs(8));
        let chain = match tls::fetch_chain(host, port, timeout, &ctx.cancel).await {
            Ok(chain) => chain,
            Err(error) => return ToolOutcome::failed(wc_core::ErrorCode::Internal, error),
        };
        let leaf = &chain[0];
        let mut findings = Vec::new();
        if leaf.subject == leaf.issuer {
            findings.push(json!({"severity": "medium", "issue": "自签名证书"}));
        }
        let algorithm = leaf.signature_algorithm.to_ascii_lowercase();
        if algorithm.contains("md5") || algorithm.contains("sha1") {
            findings.push(json!({"severity": "high", "issue": "弱签名算法", "algorithm": leaf.signature_algorithm}));
        }
        let san_matches = leaf.sans.iter().any(|name| {
            let name = name.to_ascii_lowercase();
            name == host
                || (name.starts_with("*.")
                    && host.ends_with(&name[1..])
                    && host.matches('.').count() == name.matches('.').count() + 1)
        });
        if !leaf.sans.is_empty() && !san_matches {
            findings.push(json!({"severity": "medium", "issue": "SAN 未覆盖目标主机名", "host": host, "sans": leaf.sans}));
        }
        // 简易日期检查（YYYY-MM-DD HH:MM:SS UTC 的字典序可比较）
        let now = wc_core::clock::now_rfc3339();
        let today = now.get(..10).unwrap_or("");
        if !leaf.not_after.is_empty() && today > leaf.not_after.get(..10).unwrap_or("9999") {
            findings.push(
                json!({"severity": "high", "issue": "证书已过期", "not_after": leaf.not_after}),
            );
        }
        ToolOutcome::ok(
            json!({"host": host, "port": port, "chain_length": chain.len(), "leaf": leaf, "findings": findings})
                .to_string(),
        )
    }
}

// ---------------------------------------------------------------- authz_diff

fn headers_map(value: Option<&Value>) -> Vec<(String, String)> {
    value
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(key, item)| {
                    item.as_str()
                        .map(|text| (key.clone(), text.chars().take(2000).collect()))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub struct AuthzDiffTool;

#[async_trait]
impl Tool for AuthzDiffTool {
    fn name(&self) -> &str {
        "authz_diff"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "authz_diff".into(),
            description: "匿名/低权/高权三视角请求同一资源并做动态清洗差分，输出疑似越权线索。"
                .into(),
            parameters: schema(
                json!({
                    "url": { "type": "string" },
                    "low_priv_headers": { "type": "object", "description": "如 {\"Cookie\": \"session=low\"}" },
                    "high_priv_headers": { "type": "object", "description": "如 {\"Cookie\": \"session=high\"}" },
                    "threshold": { "type": "number", "description": "相似度阈值，默认 0.98" }
                }),
                &["url", "low_priv_headers", "high_priv_headers"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(url) = args.get("url").and_then(Value::as_str) else {
            return bad_args("缺少参数 url");
        };
        let cfg = crate::sec_tools::core::net_config_of(ctx);
        let scope = scope_of(ctx);
        let threshold = args
            .get("threshold")
            .and_then(Value::as_f64)
            .unwrap_or(0.98);
        let views = [
            ("anonymous", headers_map(None)),
            ("low_priv", headers_map(args.get("low_priv_headers"))),
            ("high_priv", headers_map(args.get("high_priv_headers"))),
        ];
        let mut responses = Vec::new();
        for (name, headers) in views {
            match net::http_request(
                "GET",
                url,
                &headers,
                None,
                &cfg,
                &ctx.cancel,
                scope.as_ref(),
            )
            .await
            {
                Ok(response) => responses.push((name.to_string(), response)),
                Err(error) => {
                    return ToolOutcome::failed(
                        wc_core::ErrorCode::Internal,
                        format!("{name} 请求失败: {error}"),
                    );
                }
            }
        }
        let high_text = responses[2].1.body_text();
        let low_diff = comparator::compare(&high_text, &responses[1].1.body_text());
        let anon_diff = comparator::compare(&high_text, &responses[0].1.body_text());
        let mut findings = Vec::new();
        if low_diff.similarity < threshold {
            findings.push(json!({"view": "low_priv_vs_high_priv", "similarity": low_diff.similarity, "suspicion": "低权与高权响应不同", "added": low_diff.added_lines, "removed": low_diff.removed_lines}));
        }
        if anon_diff.similarity < threshold {
            findings.push(json!({"view": "anonymous_vs_high_priv", "similarity": anon_diff.similarity, "suspicion": "匿名与高权响应不同", "added": anon_diff.added_lines, "removed": anon_diff.removed_lines}));
        }
        ToolOutcome::ok(
            json!({
                "url": url,
                "statuses": responses.iter().map(|(name, response)| json!({"view": name, "status": response.status, "bytes": response.body.len()})).collect::<Vec<_>>(),
                "findings": findings,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- request_replay

pub struct RequestReplayTool;

#[async_trait]
impl Tool for RequestReplayTool {
    fn name(&self) -> &str {
        "request_replay"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "request_replay".into(),
            description: "重放 HTTP 请求并与基线响应做动态清洗差分，用于复核可疑点。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string" },
                    "method": { "type": "string", "description": "默认 GET" },
                    "headers": { "type": "object" },
                    "body": { "type": "string" },
                    "baseline_url": { "type": "string", "description": "可选：基线 URL（省略则与同 URL 无附加头对比）" },
                    "baseline_body": { "type": "string", "description": "可选：直接提供基线正文" }
                }),
                &["url"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(url) = args.get("url").and_then(Value::as_str) else {
            return bad_args("缺少参数 url");
        };
        let method = args
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("GET")
            .to_ascii_uppercase();
        let headers = headers_map(args.get("headers"));
        let body = args
            .get("body")
            .and_then(Value::as_str)
            .map(|text| text.as_bytes().to_vec());
        let cfg = crate::sec_tools::core::net_config_of(ctx);
        let scope = scope_of(ctx);
        let response = match net::http_request(
            &method,
            url,
            &headers,
            body,
            &cfg,
            &ctx.cancel,
            scope.as_ref(),
        )
        .await
        {
            Ok(response) => response,
            Err(error) => return ToolOutcome::failed(wc_core::ErrorCode::Internal, error),
        };
        let text = response.body_text();
        let baseline =
            if let Some(baseline_body) = args.get("baseline_body").and_then(Value::as_str) {
                Some(baseline_body.to_string())
            } else if let Some(baseline_url) = args.get("baseline_url").and_then(Value::as_str) {
                net::http_request(
                    "GET",
                    baseline_url,
                    &[],
                    None,
                    &cfg,
                    &ctx.cancel,
                    scope.as_ref(),
                )
                .await
                .ok()
                .map(|response| response.body_text())
            } else {
                None
            };
        let diff = baseline
            .as_ref()
            .map(|baseline| comparator::compare(baseline, &text));
        ToolOutcome::ok(
            json!({
                "url": response.final_url,
                "status": response.status,
                "headers": response.headers,
                "body_bytes": response.body.len(),
                "body": text.chars().take(BODY_PREVIEW * 5).collect::<String>(),
                "diff": diff,
            })
            .to_string(),
        )
    }
}

pub fn all_p2_tools() -> Vec<std::sync::Arc<dyn Tool>> {
    vec![
        std::sync::Arc::new(PortScanTool),
        std::sync::Arc::new(ServiceFingerprintTool),
        std::sync::Arc::new(SubdomainEnumerateTool),
        std::sync::Arc::new(WhoisAsnTool),
        std::sync::Arc::new(EndpointProbeTool),
        std::sync::Arc::new(HeaderAuditTool),
        std::sync::Arc::new(TlsAuditTool),
        std::sync::Arc::new(AuthzDiffTool),
        std::sync::Arc::new(RequestReplayTool),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_port_ranges_and_cidr() {
        assert_eq!(parse_port_spec("22,80,443").unwrap(), vec![22, 80, 443]);
        assert_eq!(parse_port_spec("80-82").unwrap(), vec![80, 81, 82]);
        assert!(parse_port_spec("0").is_err());
        assert_eq!(parse_port_spec("1-5000").unwrap().len(), 5000);
        assert_eq!(parse_port_spec("1-65535").unwrap().len(), 65535);
        assert!(parse_port_spec("0-10").is_err());
        assert!(parse_port_spec("100-90").is_err());
        assert!(parse_port_spec("65536").is_err());
        assert!(
            parse_port_spec_limited("1-5000", LIMITED_PORT_SCAN_PORTS).is_err(),
            "保守工具仍受 1024 端口上限约束"
        );
        assert_eq!(expand_targets("10.0.0.0/30").unwrap().len(), 4);
        assert!(expand_targets("10.0.0.0/8").is_err());
    }

    #[tokio::test]
    async fn port_scan_rejects_oversized_target_port_matrix_with_clear_error() {
        let ctx = ToolContext::new(std::path::Path::new("."));
        let outcome = PortScanTool
            .call(
                &ctx,
                json!({ "target": "10.0.0.0/22", "ports": "1-65535" }),
            )
            .await;
        assert_eq!(outcome.status, crate::registry::ToolStatus::Failed);
        assert!(
            outcome.output.contains("探测组合过大"),
            "超限应给出组合上限提示: {}",
            outcome.output
        );
        assert_eq!(outcome.error_code, Some(wc_core::ErrorCode::ToolArgs));
    }

    #[test]
    fn blackrock_shuffle_is_deterministic_and_lossless() {
        let ports: Vec<u16> = (1..=100).collect();
        let a = shuffled_ports(ports.clone(), 42);
        let b = shuffled_ports(ports.clone(), 42);
        assert_eq!(a, b);
        assert_ne!(a, ports);
        let mut sorted = a.clone();
        sorted.sort();
        assert_eq!(sorted, ports);
    }

    #[test]
    fn banner_classification() {
        assert_eq!(classify_banner("SSH-2.0-OpenSSH_9.2", 22), Some("SSH"));
        assert_eq!(classify_banner("HTTP/1.1 200 OK", 80), Some("HTTP"));
        assert_eq!(
            classify_banner("# Server\r\nredis_version:7.0", 6379),
            Some("Redis")
        );
        assert_eq!(classify_banner("garbage", 9999), None);
    }
}
