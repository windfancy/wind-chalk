//! P3 深度验证工具：参数探测 / XSS / SSRF / 上传 / 密钥扫描 / 会话 / 带外监听 / 受控 PoC。
//!
//! 高危工具默认风险档高于 `tools.allow_risk`（medium），须显式提升上限并经审批门放行。

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::net::{self, comparator};
use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::scope::ToolContext;

const PREVIEW: usize = 2000;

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

pub(crate) fn headers_map(value: Option<&Value>) -> Vec<(String, String)> {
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

pub(crate) fn named_session_headers(args: &Value) -> Vec<(String, String)> {
    let mut headers = headers_map(args.get("headers"));
    if let Some(id) = args.get("session_id").and_then(Value::as_str)
        && let Some(session) = sessions().lock().unwrap().get(id)
    {
        for (key, value) in &session.headers {
            if !headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(key))
            {
                headers.push((key.clone(), value.clone()));
            }
        }
    }
    headers
}

// ---------------------------------------------------------------- session_manage

#[derive(Debug, Clone)]
struct Session {
    headers: Vec<(String, String)>,
    created_at: String,
}

fn sessions() -> &'static Mutex<BTreeMap<String, Session>> {
    static SLOT: OnceLock<Mutex<BTreeMap<String, Session>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(BTreeMap::new()))
}

pub struct SessionManageTool;

#[async_trait]
impl Tool for SessionManageTool {
    fn name(&self) -> &str {
        "session_manage"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "session_manage".into(),
            description: "维护测试会话的登录态（Cookie/Authorization 头），供差分与探测工具通过 session_id 复用。".into(),
            parameters: schema(
                json!({
                    "action": { "type": "string", "description": "set / get / list / remove" },
                    "session_id": { "type": "string" },
                    "headers": { "type": "object", "description": "set 时的头字典" }
                }),
                &["action"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, _ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(action) = args.get("action").and_then(Value::as_str) else {
            return bad_args("缺少参数 action");
        };
        let mut map = sessions().lock().unwrap();
        match action {
            "set" => {
                let Some(id) = args.get("session_id").and_then(Value::as_str) else {
                    return bad_args("缺少 session_id");
                };
                let headers = headers_map(args.get("headers"));
                if headers.is_empty() {
                    return bad_args("headers 不能为空");
                }
                let count = headers.len();
                map.insert(
                    id.to_string(),
                    Session {
                        headers,
                        created_at: wc_core::clock::now_rfc3339(),
                    },
                );
                ToolOutcome::ok(json!({"saved": id, "header_count": count}).to_string())
            }
            "get" => {
                let Some(id) = args.get("session_id").and_then(Value::as_str) else {
                    return bad_args("缺少 session_id");
                };
                match map.get(id) {
                    Some(session) => ToolOutcome::ok(json!({"session_id": id, "headers": session.headers, "created_at": session.created_at}).to_string()),
                    None => bad_args(format!("会话不存在: {id}")),
                }
            }
            "list" => {
                let items: Vec<Value> = map
                    .keys()
                    .map(|id| json!({"session_id": id, "header_count": map[id].headers.len()}))
                    .collect();
                ToolOutcome::ok(json!({"sessions": items}).to_string())
            }
            "remove" => {
                let Some(id) = args.get("session_id").and_then(Value::as_str) else {
                    return bad_args("缺少 session_id");
                };
                ToolOutcome::ok(json!({"removed": map.remove(id).is_some()}).to_string())
            }
            other => bad_args(format!("未知 action: {other}")),
        }
    }
}

// ---------------------------------------------------------------- param_fuzz

const FUZZ_PROBES: &[&str] = &[
    "wchalk_1'\"",
    "../../../etc/passwd",
    "{{7*7}}",
    "${7*7}",
    "__proto__[polluted]=wchalk",
    "wchalk<br>",
    "\"/><script>wchalk</script>",
];

pub struct ParamFuzzTool;

#[async_trait]
impl Tool for ParamFuzzTool {
    fn name(&self) -> &str {
        "param_fuzz"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "param_fuzz".into(),
            description:
                "对指定 URL 参数发送无害识别探针并用动态清洗差分标记异常响应（不发真实利用载荷）。"
                    .into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "含待测试参数的 URL" },
                    "param": { "type": "string", "description": "要测试的参数名" },
                    "probes": { "type": "array", "items": {"type": "string"}, "description": "可选：自定义无害探针" },
                    "method": { "type": "string", "description": "默认 GET" },
                    "session_id": { "type": "string", "description": "可选：复用的登录态会话" },
                    "similarity_threshold": { "type": "number", "description": "默认 0.97" }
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
        let Ok(base) = reqwest::Url::parse(url) else {
            return bad_args("url 非法");
        };
        let cfg = crate::sec_tools::core::net_config_of(ctx);
        let scope = net::scope_from_env(ctx.env.as_deref());
        let method = args
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("GET")
            .to_ascii_uppercase();
        let headers = named_session_headers(&args);
        let threshold = args
            .get("similarity_threshold")
            .and_then(Value::as_f64)
            .unwrap_or(0.97);
        let baseline = match net::http_request(
            &method,
            base.as_str(),
            &headers,
            None,
            &cfg,
            &ctx.cancel,
            scope.as_ref(),
        )
        .await
        {
            Ok(response) => response.body_text(),
            Err(error) => {
                return ToolOutcome::failed(
                    wc_core::ErrorCode::Internal,
                    format!("基线请求失败: {error}"),
                );
            }
        };
        let probes: Vec<String> = args
            .get("probes")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .take(30)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_else(|| FUZZ_PROBES.iter().map(|probe| probe.to_string()).collect());
        let mut anomalies = Vec::new();
        for probe in &probes {
            let mut target = base.clone();
            target
                .query_pairs_mut()
                .clear()
                .extend_pairs(base.query_pairs().filter(|(key, _)| key != param))
                .append_pair(param, probe.as_str());
            if let Ok(response) = net::http_request(
                &method,
                target.as_str(),
                &headers,
                None,
                &cfg,
                &ctx.cancel,
                scope.as_ref(),
            )
            .await
            {
                let text = response.body_text();
                let diff = comparator::compare(&baseline, &text);
                let reflected = text.contains(probe.as_str());
                if diff.similarity < threshold || (reflected && probe.contains("wchalk")) {
                    anomalies.push(json!({
                        "probe": probe,
                        "status": response.status,
                        "reflected": reflected,
                        "similarity": diff.similarity,
                        "added": diff.added_lines,
                        "removed": diff.removed_lines,
                    }));
                }
            }
        }
        ToolOutcome::ok(
            json!({"url": url, "param": param, "probes": probes.len(), "anomalies": anomalies})
                .to_string(),
        )
    }
}

// ---------------------------------------------------------------- xss_probe

pub struct XssProbeTool;

#[async_trait]
impl Tool for XssProbeTool {
    fn name(&self) -> &str {
        "xss_probe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "xss_probe".into(),
            description: "用无害标记检测参数反射与 HTML 上下文转义情况（不注入可执行脚本）。"
                .into(),
            parameters: schema(
                json!({
                    "url": { "type": "string" },
                    "param": { "type": "string" },
                    "marker": { "type": "string", "description": "可选：默认 wchalk7x" },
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
        let Ok(base) = reqwest::Url::parse(url) else {
            return bad_args("url 非法");
        };
        let marker = args
            .get("marker")
            .and_then(Value::as_str)
            .unwrap_or("wchalk7x");
        let mut target = base.clone();
        target
            .query_pairs_mut()
            .clear()
            .extend_pairs(base.query_pairs().filter(|(key, _)| key != param))
            .append_pair(param, marker);
        let cfg = crate::sec_tools::core::net_config_of(ctx);
        let scope = net::scope_from_env(ctx.env.as_deref());
        let headers = named_session_headers(&args);
        let response = match net::http_request(
            "GET",
            target.as_str(),
            &headers,
            None,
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
        let reflected = text.contains(marker);
        let context = if !reflected {
            "not_reflected"
        } else if text.contains(&format!("<script>{marker}")) {
            "raw_script_context"
        } else if text.contains(&format!("=\"{marker}")) || text.contains(&format!("'{marker}")) {
            "attribute_context"
        } else {
            "html_text_escaped_or_plain"
        };
        let position = text.find(marker).map(|pos| text[..pos].chars().count());
        ToolOutcome::ok(
            json!({
                "url": response.final_url,
                "status": response.status,
                "marker": marker,
                "reflected": reflected,
                "context": context,
                "position": position,
                "preview": text.chars().take(PREVIEW).collect::<String>(),
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- ssrf_probe

pub struct SsrfProbeTool;

#[async_trait]
impl Tool for SsrfProbeTool {
    fn name(&self) -> &str {
        "ssrf_probe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ssrf_probe".into(),
            description: "把 URL 参数替换为带外监听地址或受控回连 URL，配合 oob_listener 判定 SSRF（需显式授权与审批）。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string" },
                    "param": { "type": "string" },
                    "callback_url": { "type": "string", "description": "受控回连 URL（如 http://127.0.0.1:18080/oob/ssrf）" },
                    "session_id": { "type": "string" }
                }),
                &["url", "param", "callback_url"],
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
        let Some(callback) = args.get("callback_url").and_then(Value::as_str) else {
            return bad_args("缺少参数 callback_url");
        };
        if !callback.starts_with("http://") && !callback.starts_with("https://") {
            return bad_args("callback_url 必须是 http(s) URL");
        }
        let Ok(callback_parsed) = reqwest::Url::parse(callback) else {
            return bad_args("callback_url 非法");
        };
        let callback_host = callback_parsed
            .host_str()
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(callback_host.as_str(), "127.0.0.1" | "::1" | "localhost") {
            return bad_args("callback_url 只允许指向本机回环地址（配合 oob_listener）");
        }
        let Ok(base) = reqwest::Url::parse(url) else {
            return bad_args("url 非法");
        };
        let mut target = base.clone();
        target
            .query_pairs_mut()
            .clear()
            .extend_pairs(base.query_pairs().filter(|(key, _)| key != param))
            .append_pair(param, callback);
        let cfg = crate::sec_tools::core::net_config_of(ctx);
        let scope = net::scope_from_env(ctx.env.as_deref());
        let headers = named_session_headers(&args);
        let response = match net::http_request(
            "GET",
            target.as_str(),
            &headers,
            None,
            &cfg,
            &ctx.cancel,
            scope.as_ref(),
        )
        .await
        {
            Ok(response) => response,
            Err(error) => return ToolOutcome::failed(wc_core::ErrorCode::Internal, error),
        };
        let hits = oob_hits(callback).await;
        ToolOutcome::ok(
            json!({
                "url": response.final_url,
                "status": response.status,
                "callback_url": callback,
                "oob_hits": hits,
                "note": "请再用 oob_listener status/hits 确认延迟回连",
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- upload_probe

pub struct UploadProbeTool;

#[async_trait]
impl Tool for UploadProbeTool {
    fn name(&self) -> &str {
        "upload_probe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "upload_probe".into(),
            description: "用无害文本探针检测文件上传接口对扩展名/Content-Type 的校验差异（不上传可执行内容）。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string" },
                    "field": { "type": "string", "description": "表单文件字段名，默认 file" },
                    "boundary": { "type": "string", "description": "可选：自定义 multipart boundary" },
                    "session_id": { "type": "string" }
                }),
                &["url"],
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
        let field = args.get("field").and_then(Value::as_str).unwrap_or("file");
        let boundary = args
            .get("boundary")
            .and_then(Value::as_str)
            .unwrap_or("----wchalkprobe");
        let cfg = crate::sec_tools::core::net_config_of(ctx);
        let scope = net::scope_from_env(ctx.env.as_deref());
        let mut headers = named_session_headers(&args);
        headers.push((
            "Content-Type".into(),
            format!("multipart/form-data; boundary={boundary}"),
        ));
        let probes = [
            ("probe.txt", "text/plain", "wchalk-upload-probe"),
            ("probe.phtml", "image/png", "wchalk-upload-probe"),
            ("probe", "application/octet-stream", "wchalk-upload-probe"),
        ];
        let mut results = Vec::new();
        for (filename, mime, content) in probes {
            let body = format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n{content}\r\n--{boundary}--\r\n"
            );
            if let Ok(response) = net::http_request(
                "POST",
                url,
                &headers,
                Some(body.into_bytes()),
                &cfg,
                &ctx.cancel,
                scope.as_ref(),
            )
            .await
            {
                results.push(json!({
                    "filename": filename,
                    "content_type": mime,
                    "status": response.status,
                    "bytes": response.body.len(),
                    "preview": response.body_text().chars().take(500).collect::<String>(),
                }));
            }
        }
        ToolOutcome::ok(json!({"url": url, "field": field, "results": results}).to_string())
    }
}

// ---------------------------------------------------------------- secret_scan

pub struct SecretScanTool;

#[async_trait]
impl Tool for SecretScanTool {
    fn name(&self) -> &str {
        "secret_scan"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "secret_scan".into(),
            description:
                "扫描 URL 响应或已存证据文本中的硬编码密钥/令牌模式（只报告掩码，不利用）。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "可选：要扫描的 URL" },
                    "evidence_id": { "type": "string", "description": "可选：已有证据 ID" }
                }),
                &[],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let text = if let Some(evidence_id) = args.get("evidence_id").and_then(Value::as_str) {
            match invoke_env(
                &ctx.env,
                "evidence_get",
                json!({"id": evidence_id, "limit": 100_000}),
            )
            .await
            {
                Ok(value) => value
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                Err(error) => return ToolOutcome::failed(wc_core::ErrorCode::Internal, error),
            }
        } else if let Some(url) = args.get("url").and_then(Value::as_str) {
            let cfg = crate::sec_tools::core::net_config_of(ctx);
            let scope = net::scope_from_env(ctx.env.as_deref());
            match net::http_request("GET", url, &[], None, &cfg, &ctx.cancel, scope.as_ref()).await
            {
                Ok(response) => response.body_text(),
                Err(error) => return ToolOutcome::failed(wc_core::ErrorCode::Internal, error),
            }
        } else {
            return bad_args("需要 url 或 evidence_id");
        };
        let patterns: [(&str, &str); 6] = [
            ("aws_access_key", r"AKIA[0-9A-Z]{16}"),
            ("github_token", r"gh[pousr]_[A-Za-z0-9_]{20,}"),
            (
                "private_key",
                r"-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----",
            ),
            (
                "jwt",
                r"eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
            ),
            (
                "api_key_kv",
                r#"(?i)(api[_-]?key|secret|password)\s*[:=]\s*['"]?[A-Za-z0-9_\-]{12,}"#,
            ),
            ("slack_token", r"xox[baprs]-[A-Za-z0-9-]{10,}"),
        ];
        let mut findings = Vec::new();
        for (kind, pattern) in patterns {
            let Ok(regex) = regex::Regex::new(pattern) else {
                continue;
            };
            for capture in regex.find_iter(&text).take(20) {
                let matched = capture.as_str();
                let masked = if matched.len() > 12 {
                    format!("{}…{}", &matched[..6], &matched[matched.len() - 4..])
                } else {
                    "****".to_string()
                };
                findings.push(json!({"kind": kind, "masked": masked, "offset": capture.start()}));
            }
        }
        ToolOutcome::ok(json!({"count": findings.len(), "findings": findings}).to_string())
    }
}

async fn invoke_env(
    env: &Option<Arc<dyn crate::env::ToolEnv>>,
    action: &str,
    args: Value,
) -> Result<Value, String> {
    let Some(env) = env.as_ref() else {
        return Err("工具运行环境未装配".into());
    };
    env.invoke(action, args).await
}

// ---------------------------------------------------------------- oob_listener

#[derive(Debug, Clone, serde::Serialize)]
struct OobHit {
    path: String,
    method: String,
    from: String,
    at: String,
}

fn oob_state() -> &'static tokio::sync::Mutex<(VecDeque<OobHit>, Option<OobListener>)> {
    static SLOT: OnceLock<tokio::sync::Mutex<(VecDeque<OobHit>, Option<OobListener>)>> =
        OnceLock::new();
    SLOT.get_or_init(|| tokio::sync::Mutex::new((VecDeque::new(), None)))
}

struct OobListener {
    addr: String,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

async fn oob_hits(callback: &str) -> usize {
    let needle = callback
        .split('/')
        .rev()
        .find(|part| !part.is_empty())
        .unwrap_or("");
    let guard = oob_state().lock().await;
    guard
        .0
        .iter()
        .filter(|hit| needle.is_empty() || hit.path.contains(needle))
        .count()
}

pub struct OobListenerTool;

#[async_trait]
impl Tool for OobListenerTool {
    fn name(&self) -> &str {
        "oob_listener"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "oob_listener".into(),
            description:
                "自研轻量带外 HTTP 监听（默认仅绑定 127.0.0.1 高端口），记录 SSRF/回连命中。".into(),
            parameters: schema(
                json!({
                    "action": { "type": "string", "description": "start / stop / status / hits" },
                    "port": { "type": "integer", "description": "默认 18080" },
                    "bind": { "type": "string", "description": "默认 127.0.0.1（禁止公网绑定）" }
                }),
                &["action"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, _ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(action) = args.get("action").and_then(Value::as_str) else {
            return bad_args("缺少参数 action");
        };
        let mut guard = oob_state().lock().await;
        match action {
            "status" => ToolOutcome::ok(
                json!({"running": guard.1.is_some(), "addr": guard.1.as_ref().map(|l| &l.addr), "hits": guard.0.len()})
                    .to_string(),
            ),
            "hits" => ToolOutcome::ok(json!({"hits": guard.0.iter().collect::<Vec<_>>()}).to_string()),
            "stop" => {
                if let Some(listener) = guard.1.take() {
                    listener.cancel.cancel();
                    listener.task.abort();
                    ToolOutcome::ok(json!({"stopped": true}).to_string())
                } else {
                    ToolOutcome::ok(json!({"stopped": false}).to_string())
                }
            }
            "start" => {
                if guard.1.is_some() {
                    return bad_args("带外监听已在运行");
                }
                let bind = args
                    .get("bind")
                    .and_then(Value::as_str)
                    .unwrap_or("127.0.0.1");
                if bind != "127.0.0.1" && bind != "::1" && bind != "localhost" {
                    return bad_args("出于安全考虑只允许绑定回环地址");
                }
                let port = args
                    .get("port")
                    .and_then(Value::as_u64)
                    .unwrap_or(18_080)
                    .min(65535) as u16;
                let listener = match TcpListener::bind((bind, port)).await {
                    Ok(listener) => listener,
                    Err(error) => {
                        return ToolOutcome::failed(wc_core::ErrorCode::Internal, format!("绑定监听失败: {error}"));
                    }
                };
                let addr = listener.local_addr().map(|a| a.to_string()).unwrap_or_default();
                let cancel = CancellationToken::new();
                let task_cancel = cancel.clone();
                let task = tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = task_cancel.cancelled() => break,
                            accepted = listener.accept() => {
                                let Ok((mut stream, peer)) = accepted else { break };
                                let mut reader = BufReader::new(&mut stream);
                                let mut line = String::new();
                                if reader.read_line(&mut line).await.unwrap_or(0) == 0 { continue; }
                                let parts: Vec<&str> = line.split_whitespace().collect();
                                if parts.len() >= 2 {
                                    let hit = OobHit {
                                        method: parts[0].to_string(),
                                        path: parts[1].to_string(),
                                        from: peer.to_string(),
                                        at: wc_core::clock::now_rfc3339(),
                                    };
                                    let mut state = oob_state().lock().await;
                                    state.0.push_back(hit);
                                    while state.0.len() > 500 { state.0.pop_front(); }
                                }
                                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK").await;
                            }
                        }
                    }
                });
                guard.1 = Some(OobListener { addr: addr.clone(), cancel, task });
                ToolOutcome::ok(json!({"running": true, "addr": addr}).to_string())
            }
            other => bad_args(format!("未知 action: {other}")),
        }
    }
}

// ---------------------------------------------------------------- poc_runner

pub struct PocRunnerTool;

#[async_trait]
impl Tool for PocRunnerTool {
    fn name(&self) -> &str {
        "poc_runner"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "poc_runner".into(),
            description: "受控 HTTP PoC 执行器：仅发送严格声明的请求模板，强制高风险审批、超时与取消，全部留痕。".into(),
            parameters: schema(
                json!({
                    "method": { "type": "string" },
                    "url": { "type": "string" },
                    "headers": { "type": "object" },
                    "body": { "type": "string" },
                    "timeout_seconds": { "type": "integer", "description": "可选：不超过工具超时" },
                    "purpose": { "type": "string", "description": "本次验证目的（审计留痕，必填）" }
                }),
                &["method", "url", "purpose"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Critical
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(purpose) = args
            .get("purpose")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
        else {
            return bad_args("缺少审计目的 purpose");
        };
        let Some(url) = args.get("url").and_then(Value::as_str) else {
            return bad_args("缺少参数 url");
        };
        let method = args
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("GET")
            .to_ascii_uppercase();
        if !["GET", "HEAD", "POST", "PUT", "DELETE", "PATCH", "OPTIONS"].contains(&method.as_str())
        {
            return bad_args("不支持的 HTTP 方法");
        }
        let mut cfg = crate::sec_tools::core::net_config_of(ctx);
        if let Some(timeout) = args.get("timeout_seconds").and_then(Value::as_u64) {
            cfg.timeout_seconds = timeout.min(ctx.timeout.as_secs()).max(1);
        }
        let scope = net::scope_from_env(ctx.env.as_deref());
        let headers = headers_map(args.get("headers"));
        let body = args
            .get("body")
            .and_then(Value::as_str)
            .map(|text| text.as_bytes().to_vec());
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
        ToolOutcome::ok(
            json!({
                "purpose": purpose,
                "method": method,
                "url": response.final_url,
                "status": response.status,
                "headers": response.headers,
                "body": response.body_text().chars().take(PREVIEW * 5).collect::<String>(),
                "duration_ms": response.duration_ms,
            })
            .to_string(),
        )
    }
}

pub fn all_p3_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(SessionManageTool),
        Arc::new(ParamFuzzTool),
        Arc::new(XssProbeTool),
        Arc::new(SsrfProbeTool),
        Arc::new(UploadProbeTool),
        Arc::new(SecretScanTool),
        Arc::new(OobListenerTool),
        Arc::new(PocRunnerTool),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ToolStatus;

    #[tokio::test]
    async fn session_manage_set_get_list_remove() {
        let ctx = ToolContext::new(".");
        let set = SessionManageTool
            .call(
                &ctx,
                json!({"action": "set", "session_id": "sess_1", "headers": {"Cookie": "a=b"}}),
            )
            .await;
        assert!(set.is_ok(), "{}", set.output);
        let get = SessionManageTool
            .call(&ctx, json!({"action": "get", "session_id": "sess_1"}))
            .await;
        assert!(get.output.contains("Cookie"));
        let list = SessionManageTool
            .call(&ctx, json!({"action": "list"}))
            .await;
        assert!(list.output.contains("sess_1"));
        let removed = SessionManageTool
            .call(&ctx, json!({"action": "remove", "session_id": "sess_1"}))
            .await;
        assert!(removed.output.contains("true"));
    }

    #[tokio::test]
    async fn poc_runner_requires_purpose_and_valid_method() {
        let ctx = ToolContext::new(".");
        let no_purpose = PocRunnerTool
            .call(&ctx, json!({"method": "GET", "url": "https://example.com"}))
            .await;
        assert_eq!(no_purpose.status, ToolStatus::Failed);
        let bad_method = PocRunnerTool
            .call(
                &ctx,
                json!({"method": "TRACE", "url": "https://example.com", "purpose": "验证"}),
            )
            .await;
        assert_eq!(bad_method.status, ToolStatus::Failed);
    }

    #[tokio::test]
    async fn oob_listener_rejects_non_loopback_bind() {
        let ctx = ToolContext::new(".");
        let bad = OobListenerTool
            .call(&ctx, json!({"action": "start", "bind": "0.0.0.0"}))
            .await;
        assert_eq!(bad.status, ToolStatus::Failed);
        let status = OobListenerTool
            .call(&ctx, json!({"action": "status"}))
            .await;
        assert!(status.is_ok());
    }
}
