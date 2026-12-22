//! 统一网络客户端（所有网络工具共用）：scope 校验、超时、取消、代理、响应上限。
//!
//! 重定向逐跳校验 `TargetScope`，防止授权内 URL 302 跳转到范围外目标。

pub mod comparator;
pub mod dns;
pub mod tls;

use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use crate::env::NetConfig;
use crate::target::{TargetEndpoint, TargetScope};

pub const MAX_REDIRECTS: usize = 5;
pub const MAX_HEADER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub final_url: String,
    pub duration_ms: u64,
}

impl HttpResponse {
    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// 校验 URL 是否在授权范围内（出站前与每次重定向都调用）。
pub fn ensure_in_scope(url: &str, scope: Option<&TargetScope>) -> Result<(), String> {
    let Some(scope) = scope.filter(|scope| !scope.is_empty()) else {
        return Ok(());
    };
    let parsed = reqwest::Url::parse(url).map_err(|error| format!("URL 非法: {error}"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("URL 缺少主机: {url}"))?
        .to_ascii_lowercase();
    let scheme = match parsed.scheme() {
        "http" | "https" => Some(parsed.scheme().to_string()),
        _ => return Err(format!("只支持 http/https 协议: {url}")),
    };
    let endpoint = TargetEndpoint {
        scheme,
        host,
        port: parsed.port(),
        path: (!parsed.path().is_empty() && parsed.path() != "/")
            .then(|| parsed.path().to_string()),
        method: None,
    };
    if scope.allows_endpoint(&endpoint) {
        Ok(())
    } else {
        Err(format!("目标不在授权范围内: {}", endpoint.describe()))
    }
}

pub fn scope_from_env(env: Option<&dyn crate::env::ToolEnv>) -> Option<TargetScope> {
    let text = env?.target_scope_json()?;
    TargetScope::parse_json(&text).ok().filter(|scope| !scope.is_empty())
}

/// 构造统一 HTTP 客户端。
pub fn build_client(
    cfg: &NetConfig,
    timeout: Duration,
) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!(
            "wind-chalk/",
            env!("CARGO_PKG_VERSION"),
            " (authorized security testing agent)"
        ));
    if let Some(proxy) = cfg.proxy.as_deref()
        && !proxy.trim().is_empty()
    {
        builder = builder
            .proxy(reqwest::Proxy::all(proxy).map_err(|error| format!("代理配置非法: {error}"))?);
    }
    builder.build().map_err(|error| format!("HTTP 客户端初始化失败: {error}"))
}

/// 执行 HTTP 请求（手动跟随重定向并逐跳校验 scope）。
pub async fn http_request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    cfg: &NetConfig,
    cancel: &CancellationToken,
    scope: Option<&TargetScope>,
) -> Result<HttpResponse, String> {
    let started = Instant::now();
    let timeout = Duration::from_secs(cfg.timeout_seconds.max(1));
    let client = build_client(cfg, timeout)?;
    let mut current_url = url.to_string();
    let mut current_method = method.to_ascii_uppercase();
    let mut current_body = body;
    let mut current_headers = headers.to_vec();

    for _ in 0..=MAX_REDIRECTS {
        if cancel.is_cancelled() {
            return Err("请求已取消".into());
        }
        ensure_in_scope(&current_url, scope)?;
        let mut request = client
            .request(
                reqwest::Method::from_bytes(current_method.as_bytes())
                    .map_err(|error| format!("HTTP 方法非法: {error}"))?,
                &current_url,
            );
        for (name, value) in &current_headers {
            request = request.header(name, value);
        }
        if let Some(payload) = &current_body {
            request = request.body(payload.clone());
        }
        let response = tokio::select! {
            _ = cancel.cancelled() => return Err("请求已取消".into()),
            result = request.send() => result.map_err(|error| format!("请求失败: {error}"))?,
        };
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            let Some(location) = response.headers().get("location").and_then(|v| v.to_str().ok())
            else {
                return Ok(HttpResponse {
                    status,
                    headers: vec![],
                    body: vec![],
                    final_url: current_url,
                    duration_ms: started.elapsed().as_millis() as u64,
                });
            };
            let next = reqwest::Url::parse(&current_url)
                .ok()
                .and_then(|base| base.join(location).ok())
                .ok_or_else(|| format!("重定向 URL 非法: {location}"))?
                .to_string();
            ensure_in_scope(&next, scope)?; // 先查再跳
            if [301, 302, 303].contains(&status) || current_method == "HEAD" {
                current_method = "GET".into();
                current_body = None;
            }
            current_url = next;
            current_headers.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
            continue;
        }
        let response_headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .take(64)
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    value.to_str().unwrap_or("<binary>").chars().take(1000).collect(),
                )
            })
            .collect();
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        use futures_util::StreamExt;
        while let Some(chunk) = tokio::select! {
            _ = cancel.cancelled() => return Err("请求已取消".into()),
            item = stream.next() => item,
        } {
            let chunk = chunk.map_err(|error| format!("读取响应失败: {error}"))?;
            if body.len() + chunk.len() > cfg.max_response_bytes {
                body.extend_from_slice(&chunk[..cfg.max_response_bytes.saturating_sub(body.len())]);
                break;
            }
            body.extend_from_slice(&chunk);
        }
        return Ok(HttpResponse {
            status,
            headers: response_headers,
            body,
            final_url: current_url,
            duration_ms: started.elapsed().as_millis() as u64,
        });
    }
    Err(format!("重定向次数超过 {MAX_REDIRECTS}"))
}

/// 读取 HTTP 响应头（直到 `\r\n\r\n` 或上限），用于自研 banner 探针。
pub async fn read_http_headers(
    stream: &mut TcpStream,
    deadline: Duration,
) -> Result<String, String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    let end = tokio::time::Instant::now() + deadline;
    while buf.len() < MAX_HEADER_BYTES {
        let remaining = end.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let read = tokio::time::timeout(remaining, stream.read(&mut byte))
            .await
            .map_err(|_| "读取超时".to_string())?
            .map_err(|error| format!("读取失败: {error}"))?;
        if read == 0 {
            break;
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") || buf.ends_with(b"\n\n") {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).to_string())
}

/// 向 TCP 流发送字节并刷新（探针共用）。
pub async fn write_all(stream: &mut TcpStream, data: &[u8]) -> Result<(), String> {
    stream
        .write_all(data)
        .await
        .map_err(|error| format!("写入失败: {error}"))?;
    stream
        .flush()
        .await
        .map_err(|error| format!("刷新失败: {error}"))
}

/// 从 JSON 参数提取字符串数组（供批量目标工具共用）。
pub fn string_array(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redirect_target_is_checked_against_scope() {
        let scope = TargetScope::parse_entries(&["example.com".to_string()]).unwrap();
        assert!(ensure_in_scope("https://example.com/a", Some(&scope)).is_ok());
        assert!(ensure_in_scope("https://evil.test/a", Some(&scope)).is_err());
        assert!(ensure_in_scope("https://example.com:8443/a", Some(&scope)).is_ok());
        let constrained = TargetScope::parse_entries(&["https://example.com:8443/api".to_string()]).unwrap();
        assert!(ensure_in_scope("https://example.com:8443/api/x", Some(&constrained)).is_ok());
        assert!(ensure_in_scope("https://example.com/other", Some(&constrained)).is_err());
    }

    #[test]
    fn string_array_parses_and_trims() {
        assert_eq!(
            string_array(&json!({"targets": [" a ", "", "b"]}), "targets"),
            vec!["a", "b"]
        );
    }
}
