//! P2 流量取证：本地受控 HTTP 代理捕获（不做 MITM）+ 记录检索与分段回读。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use crate::env::ToolEnv;
use crate::net;
use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::scope::ToolContext;
use crate::sec_tools::core::invoke_async;

struct ProxyHandle {
    addr: String,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

fn proxy_slot() -> &'static tokio::sync::Mutex<Option<ProxyHandle>> {
    static SLOT: std::sync::OnceLock<tokio::sync::Mutex<Option<ProxyHandle>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| tokio::sync::Mutex::new(None))
}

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

fn hop_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(name, _)| {
            !matches!(
                name.to_ascii_lowercase().as_str(),
                "host" | "proxy-connection" | "connection" | "keep-alive" | "content-length"
            )
        })
        .cloned()
        .collect()
}

/// 代理未成功落库的流量记录计数（诊断告警用）。
static DROPPED_RECORDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 代理被丢弃的流量记录数。
pub fn dropped_traffic_records() -> usize {
    DROPPED_RECORDS.load(std::sync::atomic::Ordering::Relaxed)
}

async fn record_traffic(
    env: &Option<Arc<dyn ToolEnv>>,
    session_id: &str,
    direction: &str,
    endpoint: &str,
    status_code: Option<u16>,
    raw: &str,
) {
    let Some(env) = env.as_ref() else {
        return;
    };
    if let Err(error) = env
        .invoke(
            "traffic_add",
            json!({
                "session_id": session_id,
                "direction": direction,
                "endpoint": endpoint,
                "status_code": status_code,
                "raw": raw,
            }),
        )
        .await
    {
        let total = DROPPED_RECORDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        tracing::warn!(%error, dropped = total, endpoint, direction, "流量记录落库失败");
    }
}

/// 请求体上限：超过直接回 413，绝不截断转发（避免上游按原 Content-Length 傻等/半包污染连接）。
const MAX_PROXY_BODY_BYTES: usize = 2 * 1024 * 1024;
/// 请求头读取总时限与上限。
const HEADER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
const MAX_HEADER_LINES: usize = 200;
const MAX_HEADER_BYTES: usize = 64 * 1024;

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        408 => "Request Timeout",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "",
    }
}

/// 最小 base64 编码（二进制请求/响应体存证据时保持可还原）。
fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn body_for_record(body: &[u8]) -> String {
    match std::str::from_utf8(body) {
        Ok(text) => text.to_string(),
        Err(_) => format!("[binary body base64]\n{}", base64_encode(body)),
    }
}

async fn write_status_and_close(stream: &mut TcpStream, status: u16, reason: &str) {
    let reply = format!("HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\n\r\n");
    let _ = stream.write_all(reply.as_bytes()).await;
}

async fn handle_client(
    mut stream: TcpStream,
    env: Option<Arc<dyn ToolEnv>>,
    session_id: String,
    cancel: CancellationToken,
) {
    let mut reader = BufReader::new(&mut stream);
    let mut request_line = String::new();
    if tokio::time::timeout(
        std::time::Duration::from_secs(10),
        reader.read_line(&mut request_line),
    )
    .await
    .ok()
    .and_then(|result| result.ok())
    .unwrap_or(0)
        == 0
    {
        return;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 3 {
        return;
    }
    let (method, url) = (parts[0].to_ascii_uppercase(), parts[1].to_string());
    if parts[2].starts_with("HTTP/") && method == "CONNECT" {
        write_status_and_close(&mut stream, 405, "Method Not Allowed").await;
        return;
    }
    if !url.starts_with("http://") {
        write_status_and_close(&mut stream, 400, "Bad Request").await;
        return;
    }
    // 请求头读取：总 deadline 10s + 行数/字节上限（防 Slowloris 永久占任务）
    let mut headers = Vec::new();
    let deadline = tokio::time::Instant::now() + HEADER_DEADLINE;
    let mut header_bytes = 0usize;
    loop {
        let mut line = String::new();
        match tokio::time::timeout_at(deadline, reader.read_line(&mut line)).await {
            Ok(Ok(0)) | Ok(Err(_)) => break,
            Err(_) => {
                write_status_and_close(&mut stream, 408, "Request Timeout").await;
                return;
            }
            Ok(Ok(_)) => {}
        }
        header_bytes += line.len();
        if header_bytes > MAX_HEADER_BYTES || headers.len() >= MAX_HEADER_LINES {
            write_status_and_close(&mut stream, 431, "Request Header Fields Too Large").await;
            return;
        }
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    let content_length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_PROXY_BODY_BYTES {
        write_status_and_close(&mut stream, 413, "Payload Too Large").await;
        return;
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0
        && tokio::io::AsyncReadExt::read_exact(&mut reader, &mut body)
            .await
            .is_err()
    {
        // 短读/提前断开：不转发半截请求，直接关连接
        return;
    }
    let raw_request = format!(
        "{request_line}{}\r\n\r\n{}",
        headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect::<String>(),
        body_for_record(&body)
    );
    record_traffic(&env, &session_id, "request", &url, None, &raw_request).await;

    let cfg = env.as_ref().map(|env| env.net_config()).unwrap_or_default();
    let scope = net::scope_from_env(env.as_deref());
    let response = net::http_request(
        &method,
        &url,
        &hop_headers(&headers),
        (content_length > 0).then_some(body),
        &cfg,
        &cancel,
        scope.as_ref(),
    )
    .await;
    match response {
        Ok(response) => {
            let status_line =
                format!("HTTP/1.1 {} {}\r\n", response.status, reason_phrase(response.status));
            let header_block: String = response
                .headers
                .iter()
                .filter(|(name, _)| {
                    !matches!(
                        name.to_ascii_lowercase().as_str(),
                        "transfer-encoding" | "connection" | "content-length"
                    )
                })
                .map(|(name, value)| format!("{name}: {value}\r\n"))
                .collect();
            let mut wire = Vec::new();
            wire.extend_from_slice(status_line.as_bytes());
            wire.extend_from_slice(header_block.as_bytes());
            wire.extend_from_slice(
                format!("Content-Length: {}\r\n\r\n", response.body.len()).as_bytes(),
            );
            wire.extend_from_slice(&response.body);
            let _ = stream.write_all(&wire).await;
            let raw_response = format!(
                "{status_line}{header_block}\r\n{}",
                body_for_record(&response.body)
            );
            record_traffic(
                &env,
                &session_id,
                "response",
                &response.final_url,
                Some(response.status),
                &raw_response,
            )
            .await;
        }
        Err(error) => {
            let body = format!("wind-chalk proxy error: {error}");
            let reply = format!(
                "HTTP/1.1 502 Bad Gateway\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    }
}

pub struct TrafficCaptureTool;

#[async_trait]
impl Tool for TrafficCaptureTool {
    fn name(&self) -> &str {
        "traffic_capture"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "traffic_capture".into(),
            description: "启停本地 HTTP 取证代理（仅明文 HTTP，不做 HTTPS MITM），捕获的请求/响应原文入证据库。".into(),
            parameters: schema(
                json!({
                    "action": { "type": "string", "description": "start / stop / status" },
                    "port": { "type": "integer", "description": "可选：监听端口，默认 0 自动分配" }
                }),
                &["action"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(action) = args.get("action").and_then(Value::as_str) else {
            return bad_args("缺少参数 action");
        };
        let mut slot = proxy_slot().lock().await;
        match action {
            "status" => {
                let status = slot
                    .as_ref()
                    .map(|handle| json!({"running": true, "addr": handle.addr}))
                    .unwrap_or_else(|| json!({"running": false}));
                ToolOutcome::ok(status.to_string())
            }
            "stop" => {
                if let Some(handle) = slot.take() {
                    handle.cancel.cancel();
                    handle.task.abort();
                    ToolOutcome::ok(json!({"stopped": true, "addr": handle.addr}).to_string())
                } else {
                    ToolOutcome::ok(json!({"stopped": false}).to_string())
                }
            }
            "start" => {
                if slot.is_some() {
                    return bad_args("取证代理已在运行，请先 stop");
                }
                let port = args
                    .get("port")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .min(65535) as u16;
                let listener = match TcpListener::bind(("127.0.0.1", port)).await {
                    Ok(listener) => listener,
                    Err(error) => {
                        return ToolOutcome::failed(
                            wc_core::ErrorCode::Internal,
                            format!("绑定代理失败: {error}"),
                        );
                    }
                };
                let addr = listener
                    .local_addr()
                    .map(|a| a.to_string())
                    .unwrap_or_default();
                let cancel = CancellationToken::new();
                let env = ctx.env.clone();
                let session_id = ctx
                    .env
                    .as_ref()
                    .map(|env| env.session_id().to_string())
                    .unwrap_or_default();
                let task_cancel = cancel.clone();
                let task = tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = task_cancel.cancelled() => break,
                            accepted = listener.accept() => {
                                let Ok((stream, _)) = accepted else { break };
                                let env = env.clone();
                                let session_id = session_id.clone();
                                let cancel = task_cancel.clone();
                                tokio::spawn(handle_client(stream, env, session_id, cancel));
                            }
                        }
                    }
                });
                *slot = Some(ProxyHandle {
                    addr: addr.clone(),
                    cancel,
                    task,
                });
                ToolOutcome::ok(json!({"running": true, "addr": addr, "note": "仅代理明文 HTTP；可通过 HTTP_PROXY 或 curl -x 使用"}).to_string())
            }
            other => bad_args(format!("未知 action: {other}")),
        }
    }
}

pub struct TrafficSearchTool;

#[async_trait]
impl Tool for TrafficSearchTool {
    fn name(&self) -> &str {
        "traffic_search"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "traffic_search".into(),
            description: "按端点/方向/状态码检索本会话捕获的流量记录索引。".into(),
            parameters: schema(
                json!({
                    "q": { "type": "string", "description": "可选：端点关键字" },
                    "direction": { "type": "string", "description": "可选：request / response" },
                    "limit": { "type": "integer", "description": "默认 20，上限 100" }
                }),
                &[],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        invoke_async(&ctx.env, "traffic_search", args).await
    }
}

pub struct TrafficGetTool;

#[async_trait]
impl Tool for TrafficGetTool {
    fn name(&self) -> &str {
        "traffic_get"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "traffic_get".into(),
            description: "按流量记录 ID 或证据 ID 分段回读请求/响应原文。".into(),
            parameters: schema(
                json!({
                    "id": { "type": "string", "description": "traffic_records.id 或 evidence_id" },
                    "offset": { "type": "integer" },
                    "limit": { "type": "integer", "description": "默认 12000 字符" }
                }),
                &["id"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        invoke_async(&ctx.env, "traffic_get", args).await
    }
}

pub fn all_p2_traffic_tools() -> Vec<std::sync::Arc<dyn Tool>> {
    vec![
        std::sync::Arc::new(TrafficCaptureTool),
        std::sync::Arc::new(TrafficSearchTool),
        std::sync::Arc::new(TrafficGetTool),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn traffic_capture_reports_status_and_rejects_unknown_action() {
        let ctx = ToolContext::new(".");
        let status = TrafficCaptureTool
            .call(&ctx, json!({"action": "status"}))
            .await;
        assert!(status.is_ok(), "{}", status.output);
        assert!(status.output.contains("running"));
        let bad = TrafficCaptureTool
            .call(&ctx, json!({"action": "bogus"}))
            .await;
        assert_eq!(bad.status, crate::registry::ToolStatus::Failed);
    }
}
