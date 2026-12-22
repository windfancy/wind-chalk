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
    let _ = env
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
        .await;
}

async fn handle_client(
    mut stream: TcpStream,
    env: Option<Arc<dyn ToolEnv>>,
    session_id: String,
    cancel: CancellationToken,
) {
    let mut reader = BufReader::new(&mut stream);
    let mut request_line = String::new();
    if tokio::time::timeout(std::time::Duration::from_secs(10), reader.read_line(&mut request_line))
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
        let _ = stream
            .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n")
            .await;
        return;
    }
    if !url.starts_with("http://") {
        let _ = stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            .await;
        return;
    }
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    let content_length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0)
        .min(1024 * 1024);
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        let _ = tokio::io::AsyncReadExt::read_exact(&mut reader, &mut body).await;
    }
    let raw_request = format!(
        "{request_line}{}\r\n\r\n{}",
        headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect::<String>(),
        String::from_utf8_lossy(&body)
    );
    record_traffic(&env, &session_id, "request", &url, None, &raw_request).await;

    let cfg = env
        .as_ref()
        .map(|env| env.net_config())
        .unwrap_or_default();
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
            let status_line = format!("HTTP/1.1 {} OK\r\n", response.status);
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
            wire.extend_from_slice(format!("Content-Length: {}\r\n\r\n", response.body.len()).as_bytes());
            wire.extend_from_slice(&response.body);
            let _ = stream.write_all(&wire).await;
            let raw_response = format!(
                "{status_line}{header_block}\r\n{}",
                String::from_utf8_lossy(&response.body)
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
                        return ToolOutcome::failed(wc_core::ErrorCode::Internal, format!("绑定代理失败: {error}"));
                    }
                };
                let addr = listener.local_addr().map(|a| a.to_string()).unwrap_or_default();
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
