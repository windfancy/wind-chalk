//! P4 基础安全测试补齐工具：网络发现、注入探测、敏感暴露、认证与前端线索。
//!
//! 所有探针默认使用无害标记/时间/差分判定，不发破坏性载荷；网络请求统一走 `net::http_request`
//! （逐跳授权范围校验、超时、取消、响应上限），产出可直接作为证据/发现引用。

use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

use crate::net::{self, comparator};
use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::scope::ToolContext;
use crate::sec_tools::p2::{
    LIMITED_PORT_SCAN_PORTS, check_endpoint, expand_targets, parse_port_spec_limited, scope_of,
};
use crate::sec_tools::p3::named_session_headers;

const PREVIEW_CHARS: usize = 400;

pub(crate) fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

pub(crate) fn bad_args(message: impl Into<String>) -> ToolOutcome {
    ToolOutcome::failed(wc_core::ErrorCode::ToolArgs, message)
}

pub(crate) fn net_error(message: impl Into<String>) -> ToolOutcome {
    let message = message.into();
    if message.contains("授权范围") {
        ToolOutcome::failed(wc_core::ErrorCode::ScopeViolation, message)
    } else {
        ToolOutcome::failed(wc_core::ErrorCode::Internal, message)
    }
}

pub(crate) fn preview(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let triple = (
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        );
        out.push(TABLE[(triple.0 >> 2) as usize] as char);
        out.push(TABLE[(((triple.0 & 0x03) << 4) | (triple.1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((triple.1 & 0x0f) << 2) | (triple.2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple.2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub(crate) fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.' | '_' | '~') {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) fn form_encode(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// 将参数注入 URL：GET 写查询串，POST 写 form 请求体（保留其它查询参数）。
pub(crate) fn inject_param(
    base: &str,
    param: &str,
    payload: &str,
    method: &str,
) -> Result<(String, Option<Vec<u8>>), String> {
    let mut url = reqwest::Url::parse(base).map_err(|error| format!("url 非法: {error}"))?;
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key.as_ref() != param)
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut().clear();
    if method == "GET" || method == "HEAD" {
        pairs.push((param.to_string(), payload.to_string()));
        url.query_pairs_mut().extend_pairs(pairs);
        Ok((url.to_string(), None))
    } else {
        url.query_pairs_mut().extend_pairs(pairs.iter().cloned());
        pairs.push((param.to_string(), payload.to_string()));
        Ok((url.to_string(), Some(form_encode(&pairs).into_bytes())))
    }
}

pub(crate) async fn send_http(
    ctx: &ToolContext,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
) -> Result<net::HttpResponse, ToolOutcome> {
    let cfg = crate::sec_tools::core::net_config_of(ctx);
    let scope = net::scope_from_env(ctx.env.as_deref());
    net::http_request(
        method,
        url,
        headers,
        body,
        &cfg,
        &ctx.cancel,
        scope.as_ref(),
    )
    .await
    .map_err(|error| net_error(format!("请求失败: {error}")))
}

/// 同 `send_http`，但不跟随重定向（用于观察 3xx 的 `Location` 与响应体）。
pub(crate) async fn send_http_no_redirect(
    ctx: &ToolContext,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
) -> Result<net::HttpResponse, ToolOutcome> {
    let cfg = crate::sec_tools::core::net_config_of(ctx);
    let scope = net::scope_from_env(ctx.env.as_deref());
    net::http_request_no_redirect(
        method,
        url,
        headers,
        body,
        &cfg,
        &ctx.cancel,
        scope.as_ref(),
    )
    .await
    .map_err(|error| net_error(format!("请求失败: {error}")))
}

pub(crate) fn method_of(args: &Value) -> String {
    args.get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_ascii_uppercase()
}

pub(crate) fn with_content_type(
    headers: &[(String, String)],
    content_type: &str,
) -> Vec<(String, String)> {
    let mut out = headers.to_vec();
    if !out
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        out.push(("Content-Type".to_string(), content_type.to_string()));
    }
    out
}

pub(crate) fn string_list(value: Option<&Value>, cap: usize) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .take(cap)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn sql_error_signature(body: &str) -> Option<&'static str> {
    let lower = body.to_ascii_lowercase();
    const SIGNATURES: &[(&str, &str)] = &[
        ("you have an error in your sql syntax", "mysql syntax error"),
        ("warning: mysql", "mysql warning"),
        ("mysql_fetch", "mysql_fetch"),
        ("sqlstate[", "sqlstate"),
        ("unclosed quotation mark", "mssql unclosed quote"),
        ("quoted string not properly terminated", "oracle quote error"),
        ("ora-0", "oracle ora error"),
        ("sqlite3::", "sqlite error"),
        ("syntax error at or near", "postgres syntax error"),
        ("pg_query", "postgres error"),
        ("odbc sql server driver", "odbc error"),
        ("microsoft ole db provider for sql server", "ole db error"),
    ];
    SIGNATURES
        .iter()
        .find(|(pattern, _)| lower.contains(pattern))
        .map(|(_, label)| *label)
}

fn passwd_signature(body: &str) -> Option<&'static str> {
    if body.contains("root:x:0:0") || body.contains("root:*:0:0") {
        Some("unix passwd")
    } else if body.contains("[fonts]") || body.contains("[extensions]") {
        Some("windows win.ini")
    } else if body.contains("daemon:x:") {
        Some("unix passwd")
    } else {
        None
    }
}

fn login_like(body: &str, denied_keywords: &[String]) -> bool {
    let lower = body.to_ascii_lowercase();
    let defaults = [
        "login",
        "sign in",
        "unauthorized",
        "forbidden",
        "access denied",
        "请登录",
        "无权",
        "认证",
    ];
    defaults
        .iter()
        .copied()
        .chain(denied_keywords.iter().map(String::as_str))
        .any(|keyword| lower.contains(&keyword.to_ascii_lowercase()))
}

// ---------------------------------------------------------------- sqli_probe

pub struct SqliProbeTool;

#[async_trait]
impl Tool for SqliProbeTool {
    fn name(&self) -> &str {
        "sqli_probe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "sqli_probe".into(),
            description: "SQL 注入基础探测：报错特征、布尔差分（可选时间盲注）；使用最小化无害载荷，不拖库、不写文件。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "目标 URL（含参数或配合 param）" },
                    "param": { "type": "string", "description": "待测试参数名" },
                    "method": { "type": "string", "description": "GET/POST，默认 GET" },
                    "techniques": { "type": "array", "items": {"type": "string"}, "description": "可选 error/boolean/time，默认 error+boolean" },
                    "headers": { "type": "object", "description": "可选请求头" },
                    "session_id": { "type": "string", "description": "可选登录态会话" }
                }),
                &["url", "param"],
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
        let Some(param) = args.get("param").and_then(Value::as_str) else {
            return bad_args("缺少参数 param");
        };
        let method = method_of(&args);
        let headers = named_session_headers(&args);
        let techniques = {
            let list = string_list(args.get("techniques"), 3);
            if list.is_empty() {
                vec!["error".to_string(), "boolean".to_string()]
            } else {
                list
            }
        };
        let has = |name: &str| techniques.iter().any(|item| item.eq_ignore_ascii_case(name));
        let mut tested = 0usize;
        let mut findings: Vec<Value> = Vec::new();

        let baseline = match send_http(ctx, &method, url, &headers, None).await {
            Ok(response) => response,
            Err(outcome) => return outcome,
        };
        let baseline_body = baseline.body_text();

        if has("error") {
            for payload in ["'", "\"", "')", "1'", "1\""] {
                let Ok((target, body)) = inject_param(url, param, payload, &method) else {
                    return bad_args("url 非法");
                };
                tested += 1;
                let response = match send_http(ctx, &method, &target, &headers, body).await {
                    Ok(response) => response,
                    Err(_) => continue,
                };
                let text = response.body_text();
                if let Some(signature) = sql_error_signature(&text) {
                    findings.push(json!({
                        "technique": "error",
                        "payload": payload,
                        "signature": signature,
                        "status": response.status,
                        "preview": preview(&text, PREVIEW_CHARS),
                    }));
                    break;
                }
            }
        }

        if has("boolean") {
            let pairs = [
                ("' AND '1'='1", "' AND '1'='2"),
                ("1 AND 1=1", "1 AND 1=2"),
            ];
            'outer: for (true_payload, false_payload) in pairs {
                let Ok((true_url, true_body)) =
                    inject_param(url, param, true_payload, &method)
                else {
                    return bad_args("url 非法");
                };
                let Ok((false_url, false_body)) =
                    inject_param(url, param, false_payload, &method)
                else {
                    return bad_args("url 非法");
                };
                tested += 2;
                let Ok(true_resp) =
                    send_http(ctx, &method, &true_url, &headers, true_body).await
                else {
                    continue;
                };
                let Ok(false_resp) =
                    send_http(ctx, &method, &false_url, &headers, false_body).await
                else {
                    continue;
                };
                let true_text = true_resp.body_text();
                let false_text = false_resp.body_text();
                let diff = comparator::compare(&true_text, &false_text);
                let differs_from_baseline =
                    comparator::compare(&baseline_body, &true_text).similarity < 0.999;
                if diff.similarity < 0.95 && differs_from_baseline {
                    findings.push(json!({
                        "technique": "boolean",
                        "true_payload": true_payload,
                        "false_payload": false_payload,
                        "similarity": diff.similarity,
                        "true_status": true_resp.status,
                        "false_status": false_resp.status,
                        "added": diff.added_lines,
                        "removed": diff.removed_lines,
                    }));
                    break 'outer;
                }
            }
        }

        if has("time") {
            let payload = "' AND SLEEP(2)-- ";
            let Ok((target, body)) = inject_param(url, param, payload, &method) else {
                return bad_args("url 非法");
            };
            tested += 1;
            let started = std::time::Instant::now();
            if let Ok(response) = send_http(ctx, &method, &target, &headers, body).await {
                let elapsed = started.elapsed().as_millis() as u64;
                if elapsed > baseline.duration_ms + 1500 {
                    findings.push(json!({
                        "technique": "time",
                        "payload": payload,
                        "elapsed_ms": elapsed,
                        "baseline_ms": baseline.duration_ms,
                        "status": response.status,
                    }));
                }
            }
        }

        ToolOutcome::ok(
            json!({
                "url": url,
                "param": param,
                "tested": tested,
                "vulnerable": !findings.is_empty(),
                "findings": findings,
                "note": "仅使用无害标记/时间判定；确认后请用最小化证据复测并记录 finding。",
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- lfi_probe

pub struct LfiProbeTool;

#[async_trait]
impl Tool for LfiProbeTool {
    fn name(&self) -> &str {
        "lfi_probe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "lfi_probe".into(),
            description: "路径穿越/文件包含探测：使用公开可读文件特征（passwd/win.ini）与错误特征判定，不写文件。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string" },
                    "param": { "type": "string" },
                    "method": { "type": "string", "description": "GET/POST，默认 GET" },
                    "os": { "type": "string", "description": "unix/windows/both，默认 unix" },
                    "headers": { "type": "object" },
                    "session_id": { "type": "string" }
                }),
                &["url", "param"],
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
        let Some(param) = args.get("param").and_then(Value::as_str) else {
            return bad_args("缺少参数 param");
        };
        let method = method_of(&args);
        let headers = named_session_headers(&args);
        let os = args.get("os").and_then(Value::as_str).unwrap_or("unix");
        let mut payloads: Vec<&str> = Vec::new();
        if os != "windows" {
            payloads.extend([
                "../../../../etc/passwd",
                "....//....//....//etc/passwd",
                "/etc/passwd",
            ]);
        }
        if os != "unix" {
            payloads.extend([
                "..\\..\\..\\..\\windows\\win.ini",
                "C:\\Windows\\win.ini",
            ]);
        }
        let baseline = match send_http(ctx, &method, url, &headers, None).await {
            Ok(response) => response.body_text(),
            Err(outcome) => return outcome,
        };
        let mut findings = Vec::new();
        for payload in &payloads {
            let Ok((target, body)) = inject_param(url, param, payload, &method) else {
                return bad_args("url 非法");
            };
            let response = match send_http(ctx, &method, &target, &headers, body).await {
                Ok(response) => response,
                Err(_) => continue,
            };
            let text = response.body_text();
            let signature = passwd_signature(&text);
            if let Some(signature) = signature
                && !baseline.contains(signature_head(signature))
            {
                findings.push(json!({
                    "payload": payload,
                    "signature": signature,
                    "status": response.status,
                    "preview": preview(&text, PREVIEW_CHARS),
                }));
                break;
            }
        }
        ToolOutcome::ok(
            json!({
                "url": url,
                "param": param,
                "tested": payloads.len(),
                "vulnerable": !findings.is_empty(),
                "findings": findings,
            })
            .to_string(),
        )
    }
}

fn signature_head(signature: &str) -> &'static str {
    match signature {
        "unix passwd" => "root:",
        "windows win.ini" => "[fonts]",
        _ => "",
    }
}

// ---------------------------------------------------------------- cmdi_probe

pub struct CmdiProbeTool;

#[async_trait]
impl Tool for CmdiProbeTool {
    fn name(&self) -> &str {
        "cmdi_probe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "cmdi_probe".into(),
            description: "命令注入基础探测：用回显标记（echo）判定命令拼接是否被执行；可选时间盲注判定；不执行写操作。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string" },
                    "param": { "type": "string" },
                    "method": { "type": "string", "description": "GET/POST，默认 GET" },
                    "headers": { "type": "object" },
                    "session_id": { "type": "string" }
                }),
                &["url", "param"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::High
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(url) = args.get("url").and_then(Value::as_str) else {
            return bad_args("缺少参数 url");
        };
        let Some(param) = args.get("param").and_then(Value::as_str) else {
            return bad_args("缺少参数 param");
        };
        let method = method_of(&args);
        let headers = named_session_headers(&args);
        let marker = "wchalkCMD7";
        let payloads = [
            format!(";echo {marker}"),
            format!("|echo {marker}"),
            format!("&& echo {marker}"),
            format!("$(echo {marker})"),
            format!("`echo {marker}`"),
        ];
        let baseline = match send_http(ctx, &method, url, &headers, None).await {
            Ok(response) => response.body_text(),
            Err(outcome) => return outcome,
        };
        let mut findings = Vec::new();
        for payload in &payloads {
            let Ok((target, body)) = inject_param(url, param, payload, &method) else {
                return bad_args("url 非法");
            };
            let response = match send_http(ctx, &method, &target, &headers, body).await {
                Ok(response) => response,
                Err(_) => continue,
            };
            let text = response.body_text();
            if text.contains(marker) && !baseline.contains(marker) {
                findings.push(json!({
                    "payload": payload,
                    "status": response.status,
                    "preview": preview(&text, PREVIEW_CHARS),
                }));
                break;
            }
        }
        ToolOutcome::ok(
            json!({
                "url": url,
                "param": param,
                "tested": payloads.len(),
                "vulnerable": !findings.is_empty(),
                "findings": findings,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- ssti_probe

pub struct SstiProbeTool;

#[async_trait]
impl Tool for SstiProbeTool {
    fn name(&self) -> &str {
        "ssti_probe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ssti_probe".into(),
            description: "模板注入基础探测：用算术表达式（{{7*7}} 等）检测服务端模板求值，不执行系统命令。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string" },
                    "param": { "type": "string" },
                    "method": { "type": "string", "description": "GET/POST，默认 GET" },
                    "headers": { "type": "object" },
                    "session_id": { "type": "string" }
                }),
                &["url", "param"],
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
        let Some(param) = args.get("param").and_then(Value::as_str) else {
            return bad_args("缺少参数 param");
        };
        let method = method_of(&args);
        let headers = named_session_headers(&args);
        let payloads = [
            ("{{7*7}}", "49"),
            ("${7*7}", "49"),
            ("<%= 7*7 %>", "49"),
            ("#{7*7}", "49"),
            ("${{7*7}}", "49"),
        ];
        let baseline = match send_http(ctx, &method, url, &headers, None).await {
            Ok(response) => response.body_text(),
            Err(outcome) => return outcome,
        };
        let mut findings = Vec::new();
        for (payload, expected) in payloads {
            let Ok((target, body)) = inject_param(url, param, payload, &method) else {
                return bad_args("url 非法");
            };
            let response = match send_http(ctx, &method, &target, &headers, body).await {
                Ok(response) => response,
                Err(_) => continue,
            };
            let text = response.body_text();
            if text.contains(expected) && !baseline.contains(expected) {
                findings.push(json!({
                    "payload": payload,
                    "expected": expected,
                    "status": response.status,
                    "preview": preview(&text, PREVIEW_CHARS),
                }));
                break;
            }
        }
        ToolOutcome::ok(
            json!({
                "url": url,
                "param": param,
                "tested": payloads.len(),
                "vulnerable": !findings.is_empty(),
                "findings": findings,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- xxe_probe

pub struct XxeProbeTool;

#[async_trait]
impl Tool for XxeProbeTool {
    fn name(&self) -> &str {
        "xxe_probe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "xxe_probe".into(),
            description: "XXE 基础探测：内部实体回显（默认）、file 实体文件读取判定或外部实体回连（需 callback_url）。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "接收 XML 的端点" },
                    "payload_kind": { "type": "string", "description": "internal（默认）/ external / file" },
                    "callback_url": { "type": "string", "description": "external 模式下的带外回连地址（可配合 oob_listener）" },
                    "file_path": { "type": "string", "description": "file 模式读取路径，默认 /etc/passwd" },
                    "headers": { "type": "object" },
                    "session_id": { "type": "string" }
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
        let kind = args
            .get("payload_kind")
            .and_then(Value::as_str)
            .unwrap_or("internal");
        let marker = "wchalkXXE7";
        let (entity_value, expected_signature) = match kind {
            "internal" => (marker.to_string(), Some(marker)),
            "external" => {
                let Some(callback) = args.get("callback_url").and_then(Value::as_str) else {
                    return bad_args("external 模式需要 callback_url");
                };
                (callback.to_string(), None)
            }
            "file" => {
                let path = args
                    .get("file_path")
                    .and_then(Value::as_str)
                    .unwrap_or("/etc/passwd");
                (format!("file://{path}"), Some("root:"))
            }
            other => return bad_args(format!("不支持的 payload_kind: {other}")),
        };
        let body = format!(
            "<?xml version=\"1.0\"?>\n<!DOCTYPE root [<!ENTITY xxe SYSTEM \"{entity_value}\">]>\n<root><data>&xxe;</data></root>"
        );
        let headers = with_content_type(&named_session_headers(&args), "application/xml");
        let response = match send_http(ctx, "POST", url, &headers, Some(body.into_bytes())).await {
            Ok(response) => response,
            Err(outcome) => return outcome,
        };
        let text = response.body_text();
        let hit = expected_signature.is_some_and(|signature| text.contains(signature));
        let mut findings = Vec::new();
        if hit {
            findings.push(json!({
                "payload_kind": kind,
                "signature": expected_signature,
                "status": response.status,
                "preview": preview(&text, PREVIEW_CHARS),
            }));
        } else if kind == "external" {
            findings.push(json!({
                "payload_kind": kind,
                "status": response.status,
                "note": "已发送外部实体请求；请在回调服务/oob_listener 中确认是否命中回连。",
            }));
        }
        ToolOutcome::ok(
            json!({
                "url": url,
                "payload_kind": kind,
                "vulnerable": hit,
                "findings": findings,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- exposure_probe

const DEFAULT_EXPOSURE_PATHS: &[&str] = &[
    ".git/HEAD",
    ".git/config",
    ".svn/entries",
    ".env",
    ".env.bak",
    "backup.zip",
    "www.zip",
    "site.zip",
    "backup.sql",
    "db.sql",
    ".DS_Store",
    "web.config",
    "phpinfo.php",
    "composer.lock",
    "package.json",
    "actuator/health",
    "actuator/env",
    "swagger.json",
    "openapi.json",
    "server-status",
];

fn exposure_signature(path: &str, body: &str, content_type: &str) -> Option<&'static str> {
    let lower = body.to_ascii_lowercase();
    let path = path.to_ascii_lowercase();
    let check = |patterns: &[&str]| patterns.iter().any(|pattern| lower.contains(pattern));
    if path.contains(".git/head") && (body.starts_with("ref:") || check(&["refs/heads"])) {
        return Some("git repository metadata");
    }
    if path.contains(".git/config") && check(&["[core]", "repositoryformatversion"]) {
        return Some("git config");
    }
    if path.contains(".svn/") && check(&["dir", "uuid", "svn"]) {
        return Some("svn metadata");
    }
    if path.contains(".env")
        && (check(&["app_key", "db_password", "secret", "password=", "token=", "aws_"]))
    {
        return Some("environment secrets");
    }
    if path.ends_with(".zip") && (body.starts_with("PK") || content_type.contains("zip")) {
        return Some("zip archive");
    }
    if path.ends_with(".sql") && check(&["create table", "insert into", "-- mysql", "drop table"]) {
        return Some("sql dump");
    }
    if path.ends_with(".ds_store") && (body.starts_with("Bud1") || content_type.contains("octet-stream")) {
        return Some("macOS DS_Store");
    }
    if path.ends_with("web.config") && lower.contains("<configuration") {
        return Some("iis web.config");
    }
    if path.ends_with("phpinfo.php") && check(&["php version", "phpinfo()"]) {
        return Some("phpinfo");
    }
    if path.ends_with("actuator/env") && check(&["propertysources", "activeprofiles"]) {
        return Some("spring actuator env");
    }
    if path.ends_with("actuator/health") && check(&["\"status\""]) {
        return Some("spring actuator health");
    }
    if (path.ends_with("swagger.json") || path.ends_with("openapi.json"))
        && check(&["swagger", "openapi"])
    {
        return Some("api schema");
    }
    if path.ends_with("server-status") && lower.contains("apache server status") {
        return Some("apache server-status");
    }
    if path.ends_with("composer.lock") && lower.contains("\"packages\"") {
        return Some("composer lock");
    }
    if path.ends_with("package.json") && lower.contains("\"dependencies\"") {
        return Some("package.json");
    }
    None
}

pub struct ExposureProbeTool;

#[async_trait]
impl Tool for ExposureProbeTool {
    fn name(&self) -> &str {
        "exposure_probe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "exposure_probe".into(),
            description: "敏感暴露与配置错误探测：.git/.env/备份文件/调试端点/Actuator 等，带 404 基线比对避免软 404 误报。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "站点根 URL 或路径前缀" },
                    "paths": { "type": "array", "items": {"type": "string"}, "description": "可选：自定义探测路径" },
                    "max_paths": { "type": "integer", "description": "最多探测路径数，默认 20，最大 60" },
                    "headers": { "type": "object" },
                    "session_id": { "type": "string" }
                }),
                &["url"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(base_url) = args.get("url").and_then(Value::as_str) else {
            return bad_args("缺少参数 url");
        };
        let Ok(mut base) = reqwest::Url::parse(base_url) else {
            return bad_args("url 非法");
        };
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        let max_paths = args
            .get("max_paths")
            .and_then(Value::as_u64)
            .unwrap_or(20)
            .clamp(1, 60) as usize;
        let mut paths: Vec<String> = string_list(args.get("paths"), max_paths);
        if paths.is_empty() {
            paths = DEFAULT_EXPOSURE_PATHS
                .iter()
                .take(max_paths)
                .map(|path| (*path).to_string())
                .collect();
        }
        let headers = named_session_headers(&args);
        let baseline_url = base
            .join("wchalk-404-baseline-0001")
            .map(|url| url.to_string())
            .unwrap_or_else(|_| base_url.to_string());
        let (base_status, base_body) =
            match send_http(ctx, "GET", &baseline_url, &headers, None).await {
                Ok(response) => (response.status, response.body_text()),
                Err(outcome) => return outcome,
            };
        let mut findings = Vec::new();
        for path in &paths {
            let Ok(target) = base.join(path.trim_start_matches('/')) else {
                continue;
            };
            let response = match send_http(ctx, "GET", target.as_str(), &headers, None).await {
                Ok(response) => response,
                Err(_) => continue,
            };
            let body = response.body_text();
            let content_type = response
                .header("content-type")
                .unwrap_or("")
                .to_ascii_lowercase();
            let mut reason = None;
            if let Some(signature) = exposure_signature(path, &body, &content_type) {
                reason = Some(signature.to_string());
            } else if matches!(response.status, 401 | 403) {
                reason = Some("exists but access restricted".to_string());
            }
            if reason.is_none()
                && response.status == base_status
                && comparator::compare(&base_body, &body).similarity > 0.98
            {
                continue;
            }
            if reason.is_none()
                && response.status == 200
                && (content_type.contains("zip")
                    || content_type.contains("octet-stream")
                    || body.len() > 100
                        && comparator::compare(&base_body, &body).similarity < 0.6)
            {
                reason = Some("status 200 differs from 404 baseline".to_string());
            }
            let Some(reason) = reason else {
                continue;
            };
            findings.push(json!({
                "path": path,
                "status": response.status,
                "size": response.body.len(),
                "content_type": content_type,
                "reason": reason,
                "preview": preview(&body, PREVIEW_CHARS),
            }));
        }
        ToolOutcome::ok(
            json!({
                "url": base.as_str(),
                "baseline_status": base_status,
                "tested": paths.len(),
                "findings": findings,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- cors_audit

pub struct CorsAuditTool;

#[async_trait]
impl Tool for CorsAuditTool {
    fn name(&self) -> &str {
        "cors_audit"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "cors_audit".into(),
            description: "CORS 配置审计：测试 Origin 反射、通配符与 Allow-Credentials 组合，并做预检请求检查。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string" },
                    "method": { "type": "string", "description": "用于预检请求的方法，默认 GET" },
                    "origins": { "type": "array", "items": {"type": "string"}, "description": "可选测试 Origin 列表" },
                    "headers": { "type": "object" },
                    "session_id": { "type": "string" }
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
        let method = args
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("GET")
            .to_ascii_uppercase();
        let mut origins = string_list(args.get("origins"), 5);
        if origins.is_empty() {
            origins = vec!["https://evil-wchalk.example".to_string(), "null".to_string()];
        }
        let base_headers = named_session_headers(&args);
        let mut tests = Vec::new();
        let mut findings = Vec::new();
        for origin in &origins {
            let mut headers = base_headers.clone();
            headers.push(("Origin".to_string(), origin.clone()));
            let response = match send_http(ctx, &method, url, &headers, None).await {
                Ok(response) => response,
                Err(outcome) => return outcome,
            };
            let acao = response
                .header("access-control-allow-origin")
                .map(str::to_string);
            let acac = response
                .header("access-control-allow-credentials")
                .map(str::to_string);
            let credentials = acac
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case("true"));
            let reflected = acao.as_deref() == Some(origin.as_str());
            let wildcard = acao.as_deref() == Some("*");
            let severity = if credentials && (reflected || origin == "null") {
                Some("high")
            } else if reflected {
                Some("medium")
            } else if wildcard && credentials {
                Some("high")
            } else if wildcard {
                Some("info")
            } else {
                None
            };
            tests.push(json!({
                "origin": origin,
                "phase": "simple",
                "status": response.status,
                "allow_origin": acao,
                "allow_credentials": acac,
            }));
            if let Some(severity) = severity {
                findings.push(json!({
                    "origin": origin,
                    "phase": "simple",
                    "severity": severity,
                    "reflected": reflected,
                    "wildcard": wildcard,
                    "credentials": credentials,
                }));
            }
            // 预检请求
            let mut preflight_headers = headers.clone();
            preflight_headers.push((
                "Access-Control-Request-Method".to_string(),
                method.clone(),
            ));
            if let Ok(response) =
                send_http(ctx, "OPTIONS", url, &preflight_headers, None).await
            {
                let acao = response
                    .header("access-control-allow-origin")
                    .map(str::to_string);
                let acac = response
                    .header("access-control-allow-credentials")
                    .map(str::to_string);
                let allow_methods = response
                    .header("access-control-allow-methods")
                    .map(str::to_string);
                let credentials = acac
                    .as_deref()
                    .is_some_and(|value| value.eq_ignore_ascii_case("true"));
                let reflected = acao.as_deref() == Some(origin.as_str());
                tests.push(json!({
                    "origin": origin,
                    "phase": "preflight",
                    "status": response.status,
                    "allow_origin": acao,
                    "allow_credentials": acac,
                    "allow_methods": allow_methods,
                }));
                if reflected && credentials {
                    findings.push(json!({
                        "origin": origin,
                        "phase": "preflight",
                        "severity": "high",
                        "reflected": true,
                        "credentials": true,
                    }));
                }
            }
        }
        ToolOutcome::ok(
            json!({
                "url": url,
                "method": method,
                "tests": tests,
                "findings": findings,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- param_discover

const DEFAULT_PARAM_WORDLIST: &[&str] = &[
    "id", "page", "q", "search", "keyword", "user", "username", "name", "file", "path",
    "dir", "url", "link", "redirect", "next", "callback", "debug", "test", "token", "lang",
    "view", "action", "type", "email", "sort", "order", "format", "template", "include",
];

fn push_param_candidate(
    out: &mut Vec<String>,
    seen: &mut std::collections::BTreeSet<String>,
    name: &str,
) {
    let clean = name.trim();
    if clean.is_empty() || clean.len() > 32 {
        return;
    }
    if !clean
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return;
    }
    if seen.insert(clean.to_ascii_lowercase()) {
        out.push(clean.to_string());
    }
}

fn extract_param_candidates(html: &str, limit: usize) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    if let Ok(re) = Regex::new(r#"(?i)name\s*=\s*["']([a-zA-Z_][\w.\-]{0,31})["']"#) {
        for capture in re.captures_iter(html) {
            push_param_candidate(&mut out, &mut seen, &capture[1]);
            if out.len() >= limit {
                return out;
            }
        }
    }
    if let Ok(re) = Regex::new(r#"[?&]([a-zA-Z_][\w.\-]{0,31})="#) {
        for capture in re.captures_iter(html) {
            push_param_candidate(&mut out, &mut seen, &capture[1]);
            if out.len() >= limit {
                return out;
            }
        }
    }
    out
}

pub struct ParamDiscoverTool;

#[async_trait]
impl Tool for ParamDiscoverTool {
    fn name(&self) -> &str {
        "param_discover"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "param_discover".into(),
            description: "隐藏参数发现：从页面表单/链接提取候选参数并结合常见字典，用无害标记差分返回有效参数。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string" },
                    "candidates": { "type": "array", "items": {"type": "string"}, "description": "可选：自定义候选参数名" },
                    "max_candidates": { "type": "integer", "description": "最多测试参数数，默认 25，最大 60" },
                    "method": { "type": "string", "description": "GET/POST，默认 GET" },
                    "headers": { "type": "object" },
                    "session_id": { "type": "string" }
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
        let method = method_of(&args);
        let headers = named_session_headers(&args);
        let max_candidates = args
            .get("max_candidates")
            .and_then(Value::as_u64)
            .unwrap_or(25)
            .clamp(1, 60) as usize;
        let baseline_resp = match send_http(ctx, &method, url, &headers, None).await {
            Ok(response) => response,
            Err(outcome) => return outcome,
        };
        let baseline = baseline_resp.body_text();
        let mut candidates: Vec<String> = string_list(args.get("candidates"), max_candidates);
        for item in extract_param_candidates(
            &baseline,
            max_candidates.saturating_sub(candidates.len()),
        ) {
            if !candidates.iter().any(|existing| existing == &item) {
                candidates.push(item);
            }
        }
        for item in DEFAULT_PARAM_WORDLIST {
            if candidates.len() >= max_candidates {
                break;
            }
            if !candidates.iter().any(|existing| existing == item) {
                candidates.push((*item).to_string());
            }
        }
        let marker = "wchalk9x";
        let mut discovered = Vec::new();
        for param in &candidates {
            let Ok((target, body)) = inject_param(url, param, marker, &method) else {
                return bad_args("url 非法");
            };
            let response = match send_http(ctx, &method, &target, &headers, body).await {
                Ok(response) => response,
                Err(_) => continue,
            };
            let text = response.body_text();
            let reflected = text.contains(marker);
            let diff = comparator::compare(&baseline, &text);
            if reflected || diff.similarity < 0.99 {
                discovered.push(json!({
                    "param": param,
                    "status": response.status,
                    "reflected": reflected,
                    "similarity": diff.similarity,
                }));
            }
        }
        ToolOutcome::ok(
            json!({
                "url": url,
                "tested": candidates.len(),
                "discovered": discovered,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- js_extract

fn extract_script_urls(html: &str, base_url: &str) -> Vec<String> {
    let Ok(base) = reqwest::Url::parse(base_url) else {
        return Vec::new();
    };
    let Ok(re) = Regex::new(r#"(?is)<script[^>]+src\s*=\s*["']([^"']+)["']"#) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for capture in re.captures_iter(html) {
        let raw = capture[1].trim();
        if raw.starts_with("data:") || raw.starts_with("javascript:") {
            continue;
        }
        if let Ok(joined) = base.join(raw)
            && matches!(joined.scheme(), "http" | "https")
            && seen.insert(joined.to_string())
        {
            out.push(joined.to_string());
        }
    }
    out
}

fn extract_inline_scripts(html: &str) -> Vec<String> {
    let Ok(re) = Regex::new(r#"(?is)<script([^>]*)>(.*?)</script>"#) else {
        return Vec::new();
    };
    re.captures_iter(html)
        .filter_map(|capture| {
            let attrs = capture
                .get(1)
                .map(|item| item.as_str().to_ascii_lowercase())?;
            if attrs.contains("src=") {
                return None;
            }
            let body = capture.get(2)?.as_str().to_string();
            (!body.trim().is_empty()).then_some(body)
        })
        .collect()
}

fn analyze_js(text: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut endpoints = Vec::new();
    let mut params = Vec::new();
    let mut secrets = Vec::new();
    let push_unique = |list: &mut Vec<String>, value: &str| {
        let value = value.trim();
        if value.len() < 2 || value.len() > 300 {
            return;
        }
        if !list.iter().any(|item| item == value) {
            list.push(value.to_string());
        }
    };
    if let Ok(re) = Regex::new(r#"["'`](/(?:api|v[0-9]|rest|graphql|auth|user|admin)[a-zA-Z0-9_\-./?=&%{}:]*)"#) {
        for capture in re.captures_iter(text) {
            push_unique(&mut endpoints, &capture[1]);
            if endpoints.len() >= 80 {
                break;
            }
        }
    }
    if let Ok(re) = Regex::new(r#"https?://[a-zA-Z0-9_\-.:]+(?:/[a-zA-Z0-9_\-./?=&%{}:]*)?"#) {
        for capture in re.captures_iter(text) {
            let value = capture[0].trim_end_matches([')', ',', ';', '"', '\'']);
            if !value.contains("w3.org") && !value.contains("github.com") {
                push_unique(&mut endpoints, value);
            }
            if endpoints.len() >= 80 {
                break;
            }
        }
    }
    if let Ok(re) = Regex::new(r#"[?&]([a-zA-Z_][\w.\-]{0,31})="#) {
        for capture in re.captures_iter(text) {
            push_unique(&mut params, &capture[1]);
            if params.len() >= 60 {
                break;
            }
        }
    }
    let secret_patterns = [
        r"AKIA[0-9A-Z]{16}",
        r"AIza[0-9A-Za-z_\-]{35}",
        r"sk-[A-Za-z0-9]{16,}",
        r#"(?i)(?:api[_-]?key|secret|token|password|passwd)\s*[:=]\s*["'][^"']{8,}["']"#,
    ];
    for pattern in secret_patterns {
        if let Ok(re) = Regex::new(pattern) {
            for capture in re.captures_iter(text) {
                let value = capture[0].trim();
                push_unique(&mut secrets, &preview(value, 160));
                if secrets.len() >= 30 {
                    break;
                }
            }
        }
    }
    (endpoints, params, secrets)
}

pub struct JsExtractTool;

#[async_trait]
impl Tool for JsExtractTool {
    fn name(&self) -> &str {
        "js_extract"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "js_extract".into(),
            description: "前端 JS 线索提取：抓取页面脚本与内联脚本，提取 API 端点、参数名与疑似密钥/Token 线索。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "页面 URL 或 JS 文件 URL" },
                    "max_scripts": { "type": "integer", "description": "最多抓取脚本数，默认 8，最大 20" },
                    "headers": { "type": "object" },
                    "session_id": { "type": "string" }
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
        let max_scripts = args
            .get("max_scripts")
            .and_then(Value::as_u64)
            .unwrap_or(8)
            .clamp(1, 20) as usize;
        let headers = named_session_headers(&args);
        let response = match send_http(ctx, "GET", url, &headers, None).await {
            Ok(response) => response,
            Err(outcome) => return outcome,
        };
        let is_js = response
            .header("content-type")
            .is_some_and(|value| value.to_ascii_lowercase().contains("javascript"))
            || reqwest::Url::parse(url)
                .ok()
                .is_some_and(|parsed| parsed.path().ends_with(".js"));
        let mut analyzed_texts: Vec<String> = Vec::new();
        let mut script_urls: Vec<String> = Vec::new();
        if is_js {
            analyzed_texts.push(response.body_text());
        } else {
            let page = response.body_text();
            let final_url = response.final_url.clone();
            script_urls = extract_script_urls(&page, &final_url);
            analyzed_texts.extend(extract_inline_scripts(&page));
            for script_url in script_urls.iter().take(max_scripts) {
                if let Ok(script_resp) =
                    send_http(ctx, "GET", script_url, &headers, None).await
                {
                    analyzed_texts.push(script_resp.body_text());
                }
            }
        }
        let mut endpoints = Vec::new();
        let mut params = Vec::new();
        let mut secrets = Vec::new();
        for text in &analyzed_texts {
            let (mut found_endpoints, mut found_params, mut found_secrets) = analyze_js(text);
            endpoints.append(&mut found_endpoints);
            params.append(&mut found_params);
            secrets.append(&mut found_secrets);
        }
        endpoints.sort();
        endpoints.dedup();
        params.sort();
        params.dedup();
        secrets.sort();
        secrets.dedup();
        endpoints.truncate(120);
        params.truncate(80);
        secrets.truncate(40);
        ToolOutcome::ok(
            json!({
                "url": url,
                "script_urls": script_urls,
                "scripts_analyzed": analyzed_texts.len(),
                "endpoints": endpoints,
                "params": params,
                "secret_candidates": secrets,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- host_discover

pub struct HostDiscoverTool;

#[async_trait]
impl Tool for HostDiscoverTool {
    fn name(&self) -> &str {
        "host_discover"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "host_discover".into(),
            description: "主机存活发现（TCP connect 探测常用端口，不依赖原始套接字/ICMP）：支持单 IP、主机名或 IPv4 CIDR，逐个校验授权范围。".into(),
            parameters: schema(
                json!({
                    "target": { "type": "string", "description": "IP/主机名或 IPv4 CIDR" },
                    "ports": { "type": "string", "description": "探测端口列表/范围，默认 80,443,22,445,3389,8080" },
                    "timeout_ms": { "type": "integer", "description": "单端口超时毫秒，默认 800，最大 5000" },
                    "concurrency": { "type": "integer", "description": "并发主机数，默认 16，最大 64" }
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
        let targets = match expand_targets(target) {
            Ok(targets) => targets,
            Err(error) => return bad_args(error),
        };
        let ports_text = args
            .get("ports")
            .and_then(Value::as_str)
            .unwrap_or("80,443,22,445,3389,8080");
        let ports = match parse_port_spec_limited(ports_text, LIMITED_PORT_SCAN_PORTS) {
            Ok(ports) => ports,
            Err(error) => return bad_args(error),
        };
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(800)
            .clamp(100, 5000);
        let concurrency = args
            .get("concurrency")
            .and_then(Value::as_u64)
            .unwrap_or(16)
            .clamp(1, 64) as usize;
        let scope = scope_of(ctx);
        for host in &targets {
            if let Err(error) = check_endpoint(host, None, scope.as_ref()) {
                return ToolOutcome::failed(wc_core::ErrorCode::ScopeViolation, error);
            }
        }
        let timeout = Duration::from_millis(timeout_ms);
        let results: Vec<(String, Option<u16>)> = futures_util::stream::iter(
            targets
                .into_iter()
                .take(256)
                .map(|host| {
                    let ports = ports.clone();
                    async move {
                        for port in ports {
                            let probe = TcpStream::connect((host.as_str(), port));
                            if tokio::time::timeout(timeout, probe).await.is_ok_and(|r| r.is_ok()) {
                                return (host, Some(port));
                            }
                        }
                        (host, None)
                    }
                }),
        )
        .buffer_unordered(concurrency)
        .collect()
        .await;
        let mut alive = Vec::new();
        let mut dead = Vec::new();
        for (host, port) in results {
            if let Some(port) = port {
                alive.push(json!({"host": host, "port": port}));
            } else {
                dead.push(host);
            }
        }
        ToolOutcome::ok(
            json!({
                "target": target,
                "tested": alive.len() + dead.len(),
                "alive": alive,
                "dead": dead,
                "note": "TCP connect 存活判定；未响应可能仍存活（过滤/无开放端口）。",
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- udp_scan

fn udp_probe_payload(port: u16) -> Vec<u8> {
    match port {
        53 => {
            // 最小 DNS A 查询：example.com
            let mut bytes = vec![0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
            for label in ["example", "com"] {
                bytes.push(label.len() as u8);
                bytes.extend_from_slice(label.as_bytes());
            }
            bytes.push(0);
            bytes.extend_from_slice(&[0, 1, 0, 1]);
            bytes
        }
        123 => {
            let mut bytes = vec![0u8; 48];
            bytes[0] = 0x1b;
            bytes
        }
        11211 => b"version\r\n".to_vec(),
        1900 => b"M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: ssdp:all\r\n\r\n".to_vec(),
        _ => vec![0u8],
    }
}

pub struct UdpScanTool;

#[async_trait]
impl Tool for UdpScanTool {
    fn name(&self) -> &str {
        "udp_scan"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "udp_scan".into(),
            description: "UDP 端口探测（DNS/NTP/memcached/SSDP 等常见协议探测包；响应=开放，超时=开放或过滤）。".into(),
            parameters: schema(
                json!({
                    "target": { "type": "string", "description": "目标 IP 或主机名" },
                    "ports": { "type": "string", "description": "UDP 端口列表/范围，如 53,123,161" },
                    "timeout_ms": { "type": "integer", "description": "单端口等待毫秒，默认 1000，最大 5000" }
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
        let Some(ports_text) = args.get("ports").and_then(Value::as_str) else {
            return bad_args("缺少参数 ports");
        };
        let ports = match parse_port_spec_limited(ports_text, LIMITED_PORT_SCAN_PORTS) {
            Ok(ports) => ports,
            Err(error) => return bad_args(error),
        };
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(1000)
            .clamp(100, 5000);
        let scope = scope_of(ctx);
        for port in &ports {
            if let Err(error) = check_endpoint(target, Some(*port), scope.as_ref()) {
                return ToolOutcome::failed(wc_core::ErrorCode::ScopeViolation, error);
            }
        }
        let socket = match UdpSocket::bind("0.0.0.0:0").await {
            Ok(socket) => socket,
            Err(error) => {
                return ToolOutcome::failed(
                    wc_core::ErrorCode::Internal,
                    format!("UDP socket 绑定失败: {error}"),
                );
            }
        };
        let mut results = Vec::new();
        for port in ports {
            let payload = udp_probe_payload(port);
            let state;
            let response_len;
            let response_preview;
            match socket.send_to(&payload, (target, port)).await {
                Ok(_) => {
                    let mut buf = [0u8; 512];
                    match tokio::time::timeout(
                        Duration::from_millis(timeout_ms),
                        socket.recv_from(&mut buf),
                    )
                    .await
                    {
                        Ok(Ok((len, _peer))) => {
                            state = "open";
                            response_len = len;
                            response_preview = preview(
                                &String::from_utf8_lossy(&buf[..len]),
                                PREVIEW_CHARS,
                            );
                        }
                        Ok(Err(error)) => {
                            state = "closed_or_error";
                            response_len = 0;
                            response_preview = error.to_string();
                        }
                        Err(_) => {
                            state = "open|filtered";
                            response_len = 0;
                            response_preview = String::new();
                        }
                    }
                }
                Err(error) => {
                    state = "closed_or_error";
                    response_len = 0;
                    response_preview = error.to_string();
                }
            }
            results.push(json!({
                "port": port,
                "state": state,
                "response_len": response_len,
                "preview": response_preview,
            }));
        }
        ToolOutcome::ok(
            json!({
                "target": target,
                "results": results,
                "note": "UDP 无响应（open|filtered）不能单独证明开放，需结合业务特征复核。",
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- credential_probe

struct CredentialAttempt<'a> {
    ctx: &'a ToolContext,
    url: &'a str,
    auth_mode: &'a str,
    headers: &'a [(String, String)],
    username_field: &'a str,
    password_field: &'a str,
}

impl CredentialAttempt<'_> {
    async fn send(
        &self,
        user: &str,
        pass: &str,
    ) -> Result<net::HttpResponse, ToolOutcome> {
        if self.auth_mode == "basic" {
            let token = base64_encode(format!("{user}:{pass}").as_bytes());
            let mut headers = self.headers.to_vec();
            headers.push(("Authorization".to_string(), format!("Basic {token}")));
            send_http(self.ctx, "GET", self.url, &headers, None).await
        } else {
            let headers = with_content_type(self.headers, "application/x-www-form-urlencoded");
            let pairs = vec![
                (self.username_field.to_string(), user.to_string()),
                (self.password_field.to_string(), pass.to_string()),
            ];
            send_http(
                self.ctx,
                "POST",
                self.url,
                &headers,
                Some(form_encode(&pairs).into_bytes()),
            )
            .await
        }
    }
}

pub struct CredentialProbeTool;

#[async_trait]
impl Tool for CredentialProbeTool {
    fn name(&self) -> &str {
        "credential_probe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "credential_probe".into(),
            description: "弱口令/默认口令授权探测（HTTP 表单或 Basic Auth）：显式提供候选并强制尝试次数上限防锁定，证据中口令脱敏。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string" },
                    "auth_mode": { "type": "string", "description": "form（默认）或 basic" },
                    "usernames": { "type": "array", "items": {"type": "string"} },
                    "passwords": { "type": "array", "items": {"type": "string"} },
                    "username_field": { "type": "string", "description": "表单用户名字段，默认 username" },
                    "password_field": { "type": "string", "description": "表单口令字段，默认 password" },
                    "success_keyword": { "type": "string", "description": "可选：成功响应关键字" },
                    "failure_keyword": { "type": "string", "description": "可选：失败响应关键字" },
                    "success_status": { "type": "integer", "description": "可选：成功状态码" },
                    "max_attempts": { "type": "integer", "description": "最多尝试组合数，默认 5，最大 20" },
                    "delay_ms": { "type": "integer", "description": "尝试间隔毫秒，默认 0，最大 3000" },
                    "headers": { "type": "object" },
                    "session_id": { "type": "string" }
                }),
                &["url", "usernames", "passwords"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::High
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(url) = args.get("url").and_then(Value::as_str) else {
            return bad_args("缺少参数 url");
        };
        let usernames = string_list(args.get("usernames"), 20);
        let passwords = string_list(args.get("passwords"), 20);
        if usernames.is_empty() || passwords.is_empty() {
            return bad_args("usernames 与 passwords 不能为空");
        }
        let max_attempts = args
            .get("max_attempts")
            .and_then(Value::as_u64)
            .unwrap_or(5)
            .clamp(1, 20) as usize;
        let total = usernames.len() * passwords.len();
        if total > max_attempts {
            return bad_args(format!(
                "候选组合数 {total} 超过 max_attempts={max_attempts}，为防止账号锁定请分批测试"
            ));
        }
        let auth_mode = args
            .get("auth_mode")
            .and_then(Value::as_str)
            .unwrap_or("form");
        if !matches!(auth_mode, "form" | "basic") {
            return bad_args("auth_mode 仅支持 form 或 basic");
        }
        let username_field = args
            .get("username_field")
            .and_then(Value::as_str)
            .unwrap_or("username");
        let password_field = args
            .get("password_field")
            .and_then(Value::as_str)
            .unwrap_or("password");
        let success_keyword = args.get("success_keyword").and_then(Value::as_str);
        let failure_keyword = args.get("failure_keyword").and_then(Value::as_str);
        let success_status = args
            .get("success_status")
            .and_then(Value::as_u64)
            .map(|value| value as u16);
        let headers = named_session_headers(&args);
        let delay_ms = args
            .get("delay_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(3000);
        let invalid_user = "wchalk_invalid_user_9";
        let invalid_pass = "wchalk_invalid_pass_9";
        let attempt = CredentialAttempt {
            ctx,
            url,
            auth_mode,
            headers: &headers,
            username_field,
            password_field,
        };
        let baseline = match attempt.send(invalid_user, invalid_pass).await {
            Ok(response) => response,
            Err(outcome) => return outcome,
        };
        let baseline_body = baseline.body_text();
        let mut attempts = 0usize;
        let mut found = Vec::new();
        'outer: for username in &usernames {
            for password in &passwords {
                if attempts >= max_attempts {
                    break 'outer;
                }
                if delay_ms > 0 && attempts > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                attempts += 1;
                let Ok(response) = attempt.send(username, password).await else {
                    continue;
                };
                let body = response.body_text();
                let success = if let Some(keyword) = success_keyword {
                    body.contains(keyword)
                } else if let Some(keyword) = failure_keyword {
                    !body.contains(keyword)
                } else if let Some(status) = success_status {
                    response.status == status
                } else {
                    let diff = comparator::compare(&baseline_body, &body);
                    response.status != baseline.status
                        && !matches!(response.status, 401 | 403)
                        && diff.similarity < 0.95
                };
                if success {
                    let masked = if password.chars().count() <= 1 {
                        "***".to_string()
                    } else {
                        format!("{}***", password.chars().next().unwrap_or('*'))
                    };
                    found.push(json!({
                        "username": username,
                        "password": masked,
                        "status": response.status,
                        "note": "口令已脱敏；请人工核验并避免在报告中记录明文。",
                    }));
                    break 'outer;
                }
            }
        }
        ToolOutcome::ok(
            json!({
                "url": url,
                "auth_mode": auth_mode,
                "attempts": attempts,
                "combo_total": total,
                "found": found,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- unauth_probe

pub struct UnauthProbeTool;

#[async_trait]
impl Tool for UnauthProbeTool {
    fn name(&self) -> &str {
        "unauth_probe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "unauth_probe".into(),
            description: "未授权访问探测：HTTP 资源（可对比已授权响应）或 Redis/FTP 服务的匿名/免认证访问检查。".into(),
            parameters: schema(
                json!({
                    "service": { "type": "string", "description": "http（默认）/ redis / ftp" },
                    "url": { "type": "string", "description": "service=http 时的目标 URL" },
                    "host": { "type": "string", "description": "service=redis/ftp 时的目标主机" },
                    "port": { "type": "integer", "description": "service=redis 默认 6379；ftp 默认 21" },
                    "method": { "type": "string", "description": "HTTP 方法，默认 GET" },
                    "headers": { "type": "object", "description": "未认证请求也携带的通用请求头" },
                    "auth_headers": { "type": "object", "description": "可选：已授权请求头，用作对比基线" },
                    "session_id": { "type": "string", "description": "可选：已授权登录态会话" },
                    "denied_keywords": { "type": "array", "items": {"type": "string"}, "description": "可选：判定未授权的关键字" },
                    "timeout_ms": { "type": "integer", "description": "服务探测超时，默认 1500，最大 5000" }
                }),
                &[],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::High
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let service = args
            .get("service")
            .and_then(Value::as_str)
            .unwrap_or("http");
        match service {
            "http" => {
                let Some(url) = args.get("url").and_then(Value::as_str) else {
                    return bad_args("service=http 需要 url");
                };
                let method = method_of(&args);
                let common_headers = crate::sec_tools::p3::headers_map(args.get("headers"));
                let mut authorized_headers = common_headers.clone();
                let mut explicit_auth = false;
                if let Some(map) = args.get("auth_headers").and_then(Value::as_object) {
                    for (key, value) in map {
                        if let Some(text) = value.as_str() {
                            explicit_auth = true;
                            authorized_headers
                                .retain(|(name, _)| !name.eq_ignore_ascii_case(key));
                            authorized_headers.push((key.clone(), text.to_string()));
                        }
                    }
                }
                if let Some(id) = args.get("session_id").and_then(Value::as_str) {
                    let mut session_args = args.clone();
                    session_args["session_id"] = json!(id);
                    for (key, value) in named_session_headers(&session_args) {
                        if !authorized_headers
                            .iter()
                            .any(|(name, _)| name.eq_ignore_ascii_case(&key))
                        {
                            authorized_headers.push((key, value));
                        }
                    }
                    explicit_auth = true;
                }
                let denied = {
                    let list = string_list(args.get("denied_keywords"), 10);
                    if list.is_empty() {
                        Vec::new()
                    } else {
                        list
                    }
                };
                let unauth = match send_http(ctx, &method, url, &common_headers, None).await {
                    Ok(response) => response,
                    Err(outcome) => return outcome,
                };
                let unauth_body = unauth.body_text();
                let authorized = if explicit_auth {
                    send_http(ctx, &method, url, &authorized_headers, None)
                        .await
                        .ok()
                } else {
                    None
                };
                let mut finding = false;
                let mut confidence = "low";
                let mut similarity = None;
                if let Some(authorized) = &authorized {
                    let auth_body = authorized.body_text();
                    let diff = comparator::compare(&auth_body, &unauth_body);
                    similarity = Some(diff.similarity);
                    if (200..300).contains(&authorized.status)
                        && (200..300).contains(&unauth.status)
                        && diff.similarity >= 0.9
                    {
                        finding = true;
                        confidence = "high";
                    } else if matches!(unauth.status, 401 | 403)
                        || matches!(unauth.status, 300..400)
                            && login_like(&unauth_body, &denied)
                    {
                        finding = false;
                    }
                } else if (200..300).contains(&unauth.status)
                    && !login_like(&unauth_body, &denied)
                    && unauth_body.trim().len() >= 20
                {
                    finding = true;
                    confidence = "medium";
                }
                ToolOutcome::ok(
                    json!({
                        "service": "http",
                        "url": url,
                        "unauth_status": unauth.status,
                        "authorized_status": authorized.as_ref().map(|response| response.status),
                        "similarity": similarity,
                        "unauth_access": finding,
                        "confidence": confidence,
                        "preview": preview(&unauth_body, PREVIEW_CHARS),
                    })
                    .to_string(),
                )
            }
            "redis" | "ftp" => {
                let Some(host) = args.get("host").and_then(Value::as_str) else {
                    return bad_args("service=redis/ftp 需要 host");
                };
                let default_port = if service == "redis" { 6379 } else { 21 };
                let port = args
                    .get("port")
                    .and_then(Value::as_u64)
                    .map(|value| value as u16)
                    .unwrap_or(default_port);
                let scope = scope_of(ctx);
                if let Err(error) = check_endpoint(host, Some(port), scope.as_ref()) {
                    return ToolOutcome::failed(wc_core::ErrorCode::ScopeViolation, error);
                }
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(1500)
                    .clamp(200, 5000);
                let timeout = Duration::from_millis(timeout_ms);
                let Ok(Ok(mut stream)) =
                    tokio::time::timeout(timeout, TcpStream::connect((host, port))).await
                else {
                    return ToolOutcome::failed(
                        wc_core::ErrorCode::Internal,
                        format!("连接失败: {host}:{port}"),
                    );
                };
                let mut buf = vec![0u8; 512];
                if service == "redis" {
                    let _ = stream.write_all(b"PING\r\n").await;
                    let mut read_buf = vec![0u8; 256];
                    let read = tokio::time::timeout(timeout, stream.read(&mut read_buf)).await;
                    let text = match read {
                        Ok(Ok(len)) => String::from_utf8_lossy(&read_buf[..len]).to_string(),
                        _ => String::new(),
                    };
                    let unauth_access = text.contains("+PONG");
                    let protected = text.contains("NOAUTH") || text.contains("ERR");
                    ToolOutcome::ok(
                        json!({
                            "service": "redis",
                            "host": host,
                            "port": port,
                            "response": preview(&text, PREVIEW_CHARS),
                            "unauth_access": unauth_access,
                            "protected": protected,
                        })
                        .to_string(),
                    )
                } else {
                    // FTP：先读 banner，再尝试匿名登录
                    let banner = match tokio::time::timeout(timeout, stream.read(&mut buf)).await {
                        Ok(Ok(len)) => String::from_utf8_lossy(&buf[..len]).to_string(),
                        _ => String::new(),
                    };
                    let mut responses = vec![preview(&banner, 200)];
                    let mut unauth_access = false;
                    if banner.starts_with("220") {
                        let _ = stream.write_all(b"USER anonymous\r\n").await;
                        let mut user_buf = vec![0u8; 256];
                        let user_resp =
                            match tokio::time::timeout(timeout, stream.read(&mut user_buf)).await {
                                Ok(Ok(len)) => {
                                    String::from_utf8_lossy(&user_buf[..len]).to_string()
                                }
                                _ => String::new(),
                            };
                        responses.push(preview(&user_resp, 200));
                        if user_resp.starts_with("331") || user_resp.starts_with("230") {
                            let _ = stream
                                .write_all(b"PASS anonymous@example.com\r\n")
                                .await;
                            let mut pass_buf = vec![0u8; 256];
                            let pass_resp = match tokio::time::timeout(
                                timeout,
                                stream.read(&mut pass_buf),
                            )
                            .await
                            {
                                Ok(Ok(len)) => {
                                    String::from_utf8_lossy(&pass_buf[..len]).to_string()
                                }
                                _ => String::new(),
                            };
                            responses.push(preview(&pass_resp, 200));
                            unauth_access =
                                pass_resp.starts_with("230") || user_resp.starts_with("230");
                        }
                    }
                    ToolOutcome::ok(
                        json!({
                            "service": "ftp",
                            "host": host,
                            "port": port,
                            "responses": responses,
                            "unauth_access": unauth_access,
                        })
                        .to_string(),
                    )
                }
            }
            other => bad_args(format!("不支持的 service: {other}")),
        }
    }
}

pub fn all_p4_tools() -> Vec<std::sync::Arc<dyn Tool>> {
    vec![
        std::sync::Arc::new(SqliProbeTool),
        std::sync::Arc::new(LfiProbeTool),
        std::sync::Arc::new(CmdiProbeTool),
        std::sync::Arc::new(SstiProbeTool),
        std::sync::Arc::new(XxeProbeTool),
        std::sync::Arc::new(ExposureProbeTool),
        std::sync::Arc::new(CorsAuditTool),
        std::sync::Arc::new(ParamDiscoverTool),
        std::sync::Arc::new(JsExtractTool),
        std::sync::Arc::new(HostDiscoverTool),
        std::sync::Arc::new(UdpScanTool),
        std::sync::Arc::new(CredentialProbeTool),
        std::sync::Arc::new(UnauthProbeTool),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    async fn spawn_http(
        handler: impl Fn(&str) -> (u16, Vec<(String, String)>, String) + Send + Sync + 'static,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let mut buf = [0u8; 4096];
                    loop {
                        match tokio::time::timeout(
                            Duration::from_millis(40),
                            stream.read(&mut buf),
                        )
                        .await
                        {
                            Ok(Ok(0)) | Err(_) => break,
                            Ok(Ok(n)) => {
                                data.extend_from_slice(&buf[..n]);
                                let text = String::from_utf8_lossy(&data);
                                if let Some(pos) = text.find("\r\n\r\n") {
                                    let header_len = pos + 4;
                                    let body_len = text
                                        .lines()
                                        .find_map(|line| {
                                            let lower = line.to_ascii_lowercase();
                                            lower
                                                .strip_prefix("content-length:")
                                                .and_then(|value| {
                                                    value.trim().parse::<usize>().ok()
                                                })
                                        })
                                        .unwrap_or(0);
                                    if data.len() >= header_len + body_len {
                                        break;
                                    }
                                }
                            }
                            Ok(Err(_)) => break,
                        }
                    }
                    let request = String::from_utf8_lossy(&data).to_string();
                    let (status, headers, body) = handler(&request);
                    let mut response = format!("HTTP/1.1 {status} OK\r\n");
                    response.push_str("Content-Type: text/html\r\n");
                    for (key, value) in headers {
                        response.push_str(&format!("{key}: {value}\r\n"));
                    }
                    response.push_str(&format!(
                        "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    ));
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn request_line(request: &str) -> &str {
        request.lines().next().unwrap_or("")
    }

    #[test]
    fn helper_encoding_and_detection() {
        assert_eq!(base64_encode(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(percent_encode("a b'c"), "a%20b%27c");
        assert_eq!(
            sql_error_signature("You have an error in your SQL syntax near '"),
            Some("mysql syntax error")
        );
        assert_eq!(
            passwd_signature("root:x:0:0:root:/root:/bin/bash"),
            Some("unix passwd")
        );
        assert!(
            extract_param_candidates(
                r#"<form><input name="foo"></form><a href="/x?bar=1">"#,
                10
            )
            .contains(&"foo".to_string())
        );
        assert_eq!(
            exposure_signature(".env", "APP_KEY=abc\nDB_PASSWORD=x", "text/plain"),
            Some("environment secrets")
        );
        assert_eq!(
            exposure_signature(
                ".git/HEAD",
                "ref: refs/heads/main\n",
                "text/plain"
            ),
            Some("git repository metadata")
        );
        let inline = extract_inline_scripts(
            r#"<script src="/a.js"></script><script>var x=1;</script>"#,
        );
        assert_eq!(inline, vec!["var x=1;".to_string()]);
    }

    #[tokio::test]
    async fn sqli_probe_detects_error_signature() {
        let base = spawn_http(|request| {
            let line = request_line(request).to_string();
            if line.contains("%27") || line.contains('\'') {
                (
                    500,
                    vec![],
                    "You have an error in your SQL syntax near ''".to_string(),
                )
            } else {
                (200, vec![], "normal page body".to_string())
            }
        })
        .await;
        let ctx = ToolContext::new(".");
        let outcome = SqliProbeTool
            .call(
                &ctx,
                json!({"url": format!("{base}/item?x=1"), "param": "x"}),
            )
            .await;
        assert!(outcome.is_ok(), "{}", outcome.output);
        assert!(outcome.output.contains("\"vulnerable\":true"));
        assert!(outcome.output.contains("mysql syntax error"));
    }

    #[tokio::test]
    async fn ssti_and_cmdi_probes_detect_markers() {
        let base = spawn_http(|request| {
            let line = request_line(request).to_string();
            if line.contains("7%2A7") || line.contains("7*7") || line.contains("7%2a7") {
                (200, vec![], "computed: 49".to_string())
            } else if line.contains("echo") || line.contains("wchalkCMD7") {
                (200, vec![], "output wchalkCMD7 done".to_string())
            } else {
                (200, vec![], "plain".to_string())
            }
        })
        .await;
        let ctx = ToolContext::new(".");
        let ssti = SstiProbeTool
            .call(
                &ctx,
                json!({"url": format!("{base}/render?name=x"), "param": "name"}),
            )
            .await;
        assert!(ssti.is_ok(), "{}", ssti.output);
        assert!(ssti.output.contains("\"vulnerable\":true"));
        let cmdi = CmdiProbeTool
            .call(
                &ctx,
                json!({"url": format!("{base}/run?cmd=x"), "param": "cmd"}),
            )
            .await;
        assert!(cmdi.is_ok(), "{}", cmdi.output);
        assert!(cmdi.output.contains("\"vulnerable\":true"));
    }

    #[tokio::test]
    async fn exposure_probe_flags_env_and_ignores_soft404() {
        let base = spawn_http(|request| {
            let line = request_line(request);
            if line.contains("/.env") {
                (200, vec![], "APP_KEY=secret\nDB_PASSWORD=p@ss".to_string())
            } else if line.contains("/.git/HEAD") {
                (200, vec![], "ref: refs/heads/main\n".to_string())
            } else {
                (404, vec![], "not found page".to_string())
            }
        })
        .await;
        let ctx = ToolContext::new(".");
        let outcome = ExposureProbeTool
            .call(
                &ctx,
                json!({"url": format!("{base}/"), "paths": ["missing-page", ".env", ".git/HEAD"]}),
            )
            .await;
        assert!(outcome.is_ok(), "{}", outcome.output);
        assert!(outcome.output.contains(".env"));
        assert!(outcome.output.contains(".git/HEAD"));
        assert!(!outcome.output.contains("missing-page\""));
    }

    #[tokio::test]
    async fn cors_audit_detects_reflected_credentials() {
        let base = spawn_http(|request| {
            let lower = request.to_ascii_lowercase();
            let origin = request
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower
                        .strip_prefix("origin:")
                        .map(|value| value.trim().to_string())
                })
                .unwrap_or_else(|| "none".to_string());
            let mut headers = vec![("Access-Control-Allow-Credentials".to_string(), "true".to_string())];
            if lower.contains("origin: https://evil-wchalk.example") {
                headers.push((
                    "Access-Control-Allow-Origin".to_string(),
                    "https://evil-wchalk.example".to_string(),
                ));
            } else {
                headers.push(("Access-Control-Allow-Origin".to_string(), origin));
            }
            (200, headers, "ok".to_string())
        })
        .await;
        let ctx = ToolContext::new(".");
        let outcome = CorsAuditTool
            .call(&ctx, json!({"url": format!("{base}/api/me")}))
            .await;
        assert!(outcome.is_ok(), "{}", outcome.output);
        assert!(outcome.output.contains("\"severity\":\"high\""));
        assert!(outcome.output.contains("reflected"));
    }

    #[tokio::test]
    async fn param_discover_and_js_extract_work() {
        let base = spawn_http(|request| {
            let line = request_line(request);
            if line.starts_with("GET /static/app.js") {
                (
                    200,
                    vec![("Content-Type".to_string(), "application/javascript".to_string())],
                    "const api = \"/api/v1/users\"; const k = \"AKIAABCDEFGHIJKLMNOP\";".to_string(),
                )
            } else if line.starts_with("GET /?secret_param=") || line.contains("wchalk9x") {
                (
                    200,
                    vec![],
                    "<form><input name=\"secret_param\"></form> wchalk9x".to_string(),
                )
            } else {
                (
                    200,
                    vec![],
                    "<form><input name=\"secret_param\"></form><script src=\"/static/app.js\"></script>".to_string(),
                )
            }
        })
        .await;
        let ctx = ToolContext::new(".");
        let discovered = ParamDiscoverTool
            .call(&ctx, json!({"url": format!("{base}/"), "candidates": ["secret_param"]}))
            .await;
        assert!(discovered.is_ok(), "{}", discovered.output);
        assert!(discovered.output.contains("secret_param"));
        let js = JsExtractTool
            .call(&ctx, json!({"url": format!("{base}/")}))
            .await;
        assert!(js.is_ok(), "{}", js.output);
        assert!(js.output.contains("/api/v1/users"));
        assert!(js.output.contains("AKIAABCDEFGHIJKLMNOP"));
    }

    #[tokio::test]
    async fn host_discover_and_udp_scan_local() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                if listener.accept().await.is_err() {
                    break;
                }
            }
        });
        let ctx = ToolContext::new(".");
        let host = HostDiscoverTool
            .call(
                &ctx,
                json!({"target": "127.0.0.1", "ports": tcp_port.to_string(), "timeout_ms": 500}),
            )
            .await;
        assert!(host.is_ok(), "{}", host.output);
        assert!(host.output.contains("\"alive\":[{\"host\":\"127.0.0.1\""));

        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = udp.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buf = [0u8; 256];
            if let Ok((len, peer)) = udp.recv_from(&mut buf).await {
                let _ = udp.send_to(b"pong", peer).await;
                let _ = len;
            }
        });
        let scan = UdpScanTool
            .call(
                &ctx,
                json!({"target": "127.0.0.1", "ports": udp_port.to_string(), "timeout_ms": 500}),
            )
            .await;
        assert!(scan.is_ok(), "{}", scan.output);
        assert!(scan.output.contains("\"state\":\"open\""));
    }

    #[tokio::test]
    async fn credential_and_unauth_probe_detect_http_findings() {
        let base = spawn_http(|request| {
            if request.starts_with("POST ")
                && request.contains("password=correct")
                && request.contains("username=admin")
            {
                (200, vec![], "Welcome to the dashboard".to_string())
            } else if request.starts_with("POST ") {
                (401, vec![], "Invalid credentials".to_string())
            } else {
                (
                    200,
                    vec![],
                    "dashboard content available without login session".to_string(),
                )
            }
        })
        .await;
        let ctx = ToolContext::new(".");
        let cred = CredentialProbeTool
            .call(
                &ctx,
                json!({
                    "url": format!("{base}/login"),
                    "usernames": ["admin"],
                    "passwords": ["wrong", "correct"],
                    "max_attempts": 2
                }),
            )
            .await;
        assert!(cred.is_ok(), "{}", cred.output);
        assert!(cred.output.contains("\"found\":[{"));
        assert!(cred.output.contains("c***"));
        assert!(!cred.output.contains("correct\""));

        let too_many = CredentialProbeTool
            .call(
                &ctx,
                json!({
                    "url": format!("{base}/login"),
                    "usernames": ["admin", "root"],
                    "passwords": ["a", "b", "c"],
                    "max_attempts": 2
                }),
            )
            .await;
        assert!(!too_many.is_ok());

        let unauth = UnauthProbeTool
            .call(
                &ctx,
                json!({
                    "service": "http",
                    "url": format!("{base}/admin"),
                    "auth_headers": {"Cookie": "sid=1"}
                }),
            )
            .await;
        assert!(unauth.is_ok(), "{}", unauth.output);
        assert!(unauth.output.contains("\"unauth_access\":true"));
        assert!(unauth.output.contains("\"confidence\":\"high\""));
    }

    #[tokio::test]
    async fn xxe_probe_internal_entity_echo() {
        let base = spawn_http(|request| {
            if request.contains("wchalkXXE7") {
                (200, vec![], "echo wchalkXXE7".to_string())
            } else {
                (400, vec![], "bad xml".to_string())
            }
        })
        .await;
        let ctx = ToolContext::new(".");
        let outcome = XxeProbeTool
            .call(&ctx, json!({"url": format!("{base}/xml")}))
            .await;
        assert!(outcome.is_ok(), "{}", outcome.output);
        assert!(outcome.output.contains("\"vulnerable\":true"));
        let missing = XxeProbeTool
            .call(
                &ctx,
                json!({"url": format!("{base}/xml"), "payload_kind": "external"}),
            )
            .await;
        assert!(!missing.is_ok());
    }
}
