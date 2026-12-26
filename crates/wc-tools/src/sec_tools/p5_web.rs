//! P5 Web 安全审计补齐工具：JWT、CSRF、开放重定向、GraphQL、子域接管、区域传送、WAF、HTTP 方法。
//!
//! 所有探针只发送无害标记/授权范围内的单次请求，产出可直接作为证据/发现引用的结构化结果。

use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256, Sha384, Sha512};

use crate::net::{self, dns};
use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::scope::ToolContext;
use crate::sec_tools::p1::check_host_scope;
use crate::sec_tools::p3::named_session_headers;
use crate::sec_tools::p4_basic::{
    bad_args, form_encode, inject_param, method_of, net_error, schema, send_http,
    send_http_no_redirect, string_list, with_content_type,
};

fn preview(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn b64url_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut bits: u32 = 0;
    let mut nbits: u32 = 0;
    let mut out = Vec::new();
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ => return Err(format!("非法 base64url 字符: {}", byte as char)),
        };
        bits = (bits << 6) | u32::from(value);
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((bits >> nbits) as u8);
        }
    }
    Ok(out)
}

fn b64url_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map(u32::from).unwrap_or(0);
        let b2 = chunk.get(2).copied().map(u32::from).unwrap_or(0);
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
    out.trim_end_matches('=').to_string()
}

fn sha256(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

fn sha384(data: &[u8]) -> Vec<u8> {
    Sha384::digest(data).to_vec()
}

fn sha512(data: &[u8]) -> Vec<u8> {
    Sha512::digest(data).to_vec()
}

fn hmac_with(key: &[u8], message: &[u8], block: usize, digest: fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let mut normalized = vec![0u8; block];
    if key.len() > block {
        let hashed = digest(key);
        let len = hashed.len().min(block);
        normalized[..len].copy_from_slice(&hashed[..len]);
    } else {
        normalized[..key.len()].copy_from_slice(key);
    }
    let mut inner = vec![0x36u8; block];
    let mut outer = vec![0x5cu8; block];
    for index in 0..block {
        inner[index] ^= normalized[index];
        outer[index] ^= normalized[index];
    }
    inner.extend_from_slice(message);
    let inner_hash = digest(&inner);
    outer.extend_from_slice(&inner_hash);
    digest(&outer)
}

fn hmac_jwt(alg: &str, key: &[u8], message: &[u8]) -> Option<Vec<u8>> {
    match alg {
        "HS256" => Some(hmac_with(key, message, 64, sha256)),
        "HS384" => Some(hmac_with(key, message, 128, sha384)),
        "HS512" => Some(hmac_with(key, message, 128, sha512)),
        _ => None,
    }
}

const WEAK_JWT_SECRETS: &[&str] = &[
    "secret",
    "password",
    "123456",
    "1234567890",
    "changeme",
    "jwt",
    "key",
    "test",
    "admin",
    "qwerty",
    "your-256-bit-secret",
    "your-secret-key",
    "supersecret",
    "wind-chalk",
    "wchalk",
];

/// 解出 JWT 签名串（去掉 `=` 填充）并判断是否命中弱密钥。
fn matches_hmac_signature(alg: &str, key: &[u8], signing_input: &str, signature: &str) -> bool {
    let Some(expected) = hmac_jwt(alg, key, signing_input.as_bytes()) else {
        return false;
    };
    b64url_encode(&expected) == signature.trim_end_matches('=')
}

// ---------------------------------------------------------------- jwt_audit

pub struct JwtAuditTool;

#[async_trait]
impl Tool for JwtAuditTool {
    fn name(&self) -> &str {
        "jwt_audit"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "jwt_audit".into(),
            description: "JWT 安全审计（离线，不发请求）：解码 header/payload，检测 alg=none、弱 HMAC 密钥、过期/缺少 exp、可疑 kid 与远程密钥 URL。".into(),
            parameters: schema(
                json!({
                    "token": { "type": "string", "description": "JWT 字符串（可带 Bearer 前缀）" },
                    "secrets": { "type": "array", "items": {"type": "string"}, "description": "可选：额外弱密钥字典" },
                    "max_secrets": { "type": "integer", "description": "最多尝试的弱密钥数量，默认 50，最大 500" }
                }),
                &["token"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, _ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(raw) = args.get("token").and_then(Value::as_str) else {
            return bad_args("缺少参数 token");
        };
        let token = raw.trim().trim_start_matches("Bearer ").trim();
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() == 5 {
            return bad_args("JWE（5 段）暂不支持，请提供 JWS 形式的 JWT");
        }
        if parts.len() != 3 {
            return bad_args("token 不是合法的 JWT（需要 3 段 header.payload.signature）");
        }
        let header_bytes = match b64url_decode(parts[0]) {
            Ok(bytes) => bytes,
            Err(error) => return bad_args(format!("header 解码失败: {error}")),
        };
        let payload_bytes = match b64url_decode(parts[1]) {
            Ok(bytes) => bytes,
            Err(error) => return bad_args(format!("payload 解码失败: {error}")),
        };
        let header: Value = match serde_json::from_slice(&header_bytes) {
            Ok(value) => value,
            Err(error) => return bad_args(format!("header 不是合法 JSON: {error}")),
        };
        let payload: Value = match serde_json::from_slice(&payload_bytes) {
            Ok(value) => value,
            Err(error) => return bad_args(format!("payload 不是合法 JSON: {error}")),
        };

        let alg = header
            .get("alg")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let alg_upper = alg.to_ascii_uppercase();
        let signature_present = !parts[2].trim().is_empty();
        let mut findings: Vec<Value> = Vec::new();

        if alg_upper == "NONE" || alg.is_empty() {
            findings.push(json!({
                "id": "alg_none",
                "severity": "high",
                "title": "alg=none 可绕过签名校验",
                "detail": if alg.is_empty() { "header 缺少 alg 字段" } else { "header 声明 alg=none，若服务端接受无签名/空签名令牌即可伪造任意身份" },
            }));
        }

        let mut weak_secret: Option<String> = None;
        let mut tried = 0usize;
        if alg_upper.starts_with("HS") {
            let max_secrets = args
                .get("max_secrets")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .min(500) as usize;
            let mut candidates: Vec<String> =
                WEAK_JWT_SECRETS.iter().map(|s| s.to_string()).collect();
            candidates.extend(string_list(args.get("secrets"), 200));
            let signing_input = format!("{}.{}", parts[0], parts[1]);
            for candidate in &candidates {
                if tried >= max_secrets {
                    break;
                }
                tried += 1;
                if matches_hmac_signature(
                    &alg_upper,
                    candidate.as_bytes(),
                    &signing_input,
                    parts[2],
                ) {
                    weak_secret = Some(candidate.clone());
                    break;
                }
            }
            if let Some(secret) = &weak_secret {
                findings.push(json!({
                    "id": "weak_hmac_secret",
                    "severity": "high",
                    "title": "HMAC 密钥可被弱字典猜解",
                    "detail": format!("使用密钥 {:?} 可复现签名，攻击者可伪造任意令牌", secret),
                    "secret": secret,
                }));
            } else if signature_present {
                findings.push(json!({
                    "id": "hmac_secret_not_found",
                    "severity": "info",
                    "title": "常见弱密钥未命中",
                    "detail": format!("已尝试 {tried} 个候选密钥未复现签名，不代表密钥安全"),
                }));
            } else {
                findings.push(json!({
                    "id": "empty_signature",
                    "severity": "high",
                    "title": "HMAC 令牌签名为空",
                    "detail": "HS* 算法下签名为空，若服务端未拒绝空签名即可伪造",
                }));
            }
        } else if !alg_upper.starts_with("RS")
            && !alg_upper.starts_with("ES")
            && !alg_upper.starts_with("PS")
            && !alg_upper.starts_with("ED")
            && !alg_upper.is_empty()
            && alg_upper != "NONE"
        {
            findings.push(json!({
                "id": "unusual_alg",
                "severity": "info",
                "title": "非标准算法",
                "detail": format!("alg={alg} 不属于常见 JWS 算法族"),
            }));
        }

        if let Some(object) = payload.as_object() {
            match object.get("exp").and_then(Value::as_i64) {
                None => findings.push(json!({
                    "id": "missing_exp",
                    "severity": "medium",
                    "title": "缺少 exp 过期时间",
                    "detail": "令牌永不过期，泄露后长期有效",
                })),
                Some(exp) if exp < now_unix() as i64 => findings.push(json!({
                    "id": "expired_token",
                    "severity": "medium",
                    "title": "令牌已过期",
                    "detail": format!("exp={exp}，当前时间 {}", now_unix()),
                })),
                Some(_) => {}
            }
            if let Some(nbf) = object.get("nbf").and_then(Value::as_i64)
                && nbf > now_unix() as i64
            {
                findings.push(json!({
                    "id": "not_yet_valid",
                    "severity": "info",
                    "title": "nbf 在未来",
                    "detail": format!("nbf={nbf}"),
                }));
            }
            if object.get("aud").is_none() || object.get("iss").is_none() {
                findings.push(json!({
                    "id": "missing_aud_or_iss",
                    "severity": "info",
                    "title": "缺少 aud/iss 约束",
                    "detail": "未约束签发者/受众时，其它服务的同密钥令牌可能被重放",
                }));
            }
        }

        if header.get("jku").is_some() || header.get("x5u").is_some() {
            findings.push(json!({
                "id": "remote_key_url",
                "severity": "medium",
                "title": "header 含 jku/x5u 远程密钥地址",
                "detail": "若服务端按该 URL 取密钥，可能导致密钥注入/SSRF",
            }));
        }
        if let Some(kid) = header.get("kid").and_then(Value::as_str)
            && (kid.contains("..")
                || kid.contains("://")
                || kid.contains('/')
                || kid.contains('\\'))
        {
            findings.push(json!({
                "id": "suspicious_kid",
                "severity": "medium",
                "title": "可疑 kid 值",
                "detail": format!("kid={kid:?} 含路径或 URL 字符，可能存在路径穿越/注入"),
                "kid": kid,
            }));
        }

        let severity_max = findings
            .iter()
            .filter_map(|item| item.get("severity").and_then(Value::as_str))
            .fold("none", |acc, sev| match (acc, sev) {
                (_, "high") => "high",
                ("high", _) => "high",
                (_, "medium") => "medium",
                ("medium", _) => "medium",
                ("low", _) => "low",
                (_, "low") => "low",
                ("info", _) => "info",
                (_, "info") => "info",
                (acc, _) => acc,
            });

        ToolOutcome::ok(
            json!({
                "alg": alg,
                "signature_present": signature_present,
                "header": header,
                "payload": payload,
                "weak_secret": weak_secret,
                "tried_secrets": tried,
                "max_severity": severity_max,
                "findings": findings,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- csrf_audit

fn parse_cookie(cookie: &str) -> Value {
    let mut parts = cookie.split(';');
    let pair = parts.next().unwrap_or("").trim();
    let name = pair.split('=').next().unwrap_or("").trim().to_string();
    let mut secure = false;
    let mut http_only = false;
    let mut same_site: Option<String> = None;
    for attr in parts {
        let attr = attr.trim();
        let lower = attr.to_ascii_lowercase();
        if lower == "secure" {
            secure = true;
        } else if lower == "httponly" {
            http_only = true;
        } else if let Some(value) = lower.strip_prefix("samesite=") {
            same_site = Some(value.trim().to_string());
        }
    }
    json!({
        "name": name,
        "secure": secure,
        "http_only": http_only,
        "same_site": same_site,
    })
}

fn forms_of(html: &str) -> Vec<Value> {
    let form_re = Regex::new(r"(?is)<form\b([^>]*)>(.*?)</form>").unwrap();
    let attr_re = Regex::new(r#"(?is)(\w+)\s*=\s*["']([^"']*)["']"#).unwrap();
    let input_re = Regex::new(r"(?is)<input\b([^>]*)>").unwrap();
    let mut out = Vec::new();
    for caps in form_re.captures_iter(html) {
        let attrs: std::collections::HashMap<String, String> = attr_re
            .captures_iter(&caps[1])
            .map(|c| (c[1].to_ascii_lowercase(), c[2].to_string()))
            .collect();
        let method = attrs
            .get("method")
            .cloned()
            .unwrap_or_else(|| "get".into())
            .to_ascii_uppercase();
        let action = attrs.get("action").cloned().unwrap_or_default();
        let mut fields: Vec<String> = Vec::new();
        let mut token_fields: Vec<String> = Vec::new();
        for input in input_re.captures_iter(&caps[2]) {
            let input_attrs: std::collections::HashMap<String, String> = attr_re
                .captures_iter(&input[1])
                .map(|c| (c[1].to_ascii_lowercase(), c[2].to_string()))
                .collect();
            let Some(name) = input_attrs.get("name") else {
                continue;
            };
            fields.push(name.clone());
            let lower = name.to_ascii_lowercase();
            if lower.contains("csrf")
                || lower.contains("token")
                || lower.contains("nonce")
                || lower.contains("authenticity")
            {
                token_fields.push(name.clone());
            }
        }
        out.push(json!({
            "method": method,
            "action": action,
            "fields": fields,
            "token_fields": token_fields,
        }));
    }
    out
}

pub struct CsrfAuditTool;

#[async_trait]
impl Tool for CsrfAuditTool {
    fn name(&self) -> &str {
        "csrf_audit"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "csrf_audit".into(),
            description: "CSRF 审计：检查表单是否缺少 token 字段、Cookie 的 SameSite/Secure/HttpOnly 属性，并以伪造 Origin 复放对比验证 Origin/Referer 校验。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "待测页面/接口 URL" },
                    "method": { "type": "string", "description": "状态变更请求方法，默认 POST" },
                    "fields": { "type": "object", "description": "可选：伪造请求携带的表单字段" },
                    "origins": { "type": "array", "items": {"type": "string"}, "description": "可选：测试用伪造 Origin 列表" },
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
            .map(str::to_ascii_uppercase)
            .unwrap_or_else(|| "POST".to_string());
        let base_headers = named_session_headers(&args);
        let fields: Vec<(String, String)> = args
            .get("fields")
            .and_then(Value::as_object)
            .map(|obj| {
                obj.iter()
                    .map(|(key, value)| {
                        let text = match value {
                            Value::String(text) => text.clone(),
                            other => other.to_string(),
                        };
                        (key.clone(), text)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let form_headers = with_content_type(&base_headers, "application/x-www-form-urlencoded");

        let baseline = match send_http_no_redirect(ctx, &method, url, &form_headers, None).await {
            Ok(response) => response,
            Err(error) => return error,
        };
        let page = if method == "GET" {
            baseline.clone()
        } else {
            match send_http(ctx, "GET", url, &base_headers, None).await {
                Ok(response) => response,
                Err(_) => baseline.clone(),
            }
        };
        let html = String::from_utf8_lossy(&page.body).to_string();
        let forms = forms_of(&html);

        let mut cookies: Vec<Value> = page
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
            .map(|(_, value)| parse_cookie(value))
            .collect();

        let mut findings: Vec<Value> = Vec::new();
        for cookie in &cookies {
            let name = cookie.get("name").and_then(Value::as_str).unwrap_or("");
            if cookie.get("same_site").and_then(Value::as_str).is_none() {
                findings.push(json!({
                    "id": "cookie_samesite_missing",
                    "severity": "low",
                    "title": "Cookie 缺少 SameSite 属性",
                    "detail": format!("cookie {name} 未设置 SameSite，跨站请求可能自动携带"),
                    "cookie": name,
                }));
            }
            if cookie.get("secure").and_then(Value::as_bool) == Some(false) {
                findings.push(json!({
                    "id": "cookie_secure_missing",
                    "severity": "low",
                    "title": "Cookie 缺少 Secure 属性",
                    "detail": format!("cookie {name} 未设置 Secure"),
                    "cookie": name,
                }));
            }
            if cookie.get("http_only").and_then(Value::as_bool) == Some(false) {
                findings.push(json!({
                    "id": "cookie_httponly_missing",
                    "severity": "info",
                    "title": "Cookie 缺少 HttpOnly 属性",
                    "detail": format!("cookie {name} 未设置 HttpOnly，可被脚本读取"),
                    "cookie": name,
                }));
            }
        }
        for form in &forms {
            let is_post = form.get("method").and_then(Value::as_str) == Some("POST");
            let has_token = form
                .get("token_fields")
                .and_then(Value::as_array)
                .map(|items| !items.is_empty())
                .unwrap_or(false);
            if is_post && !has_token {
                findings.push(json!({
                    "id": "form_missing_csrf_token",
                    "severity": "medium",
                    "title": "POST 表单缺少 CSRF token 字段",
                    "detail": format!("action={:?}", form.get("action").and_then(Value::as_str).unwrap_or("")),
                    "form": form,
                }));
            }
        }

        // 伪造 Origin 复放：对比同源 Origin 与无 Origin 的响应
        let mut origins = string_list(args.get("origins"), 3);
        if origins.is_empty() {
            origins = vec!["https://evil-wchalk.example".to_string()];
        }
        let body = if fields.is_empty() {
            None
        } else {
            Some(form_encode(&fields).into_bytes())
        };
        let same_origin: Vec<(String, String)> = {
            let mut headers = form_headers.clone();
            if let Ok(parsed) = reqwest::Url::parse(url)
                && let Some(host) = parsed.host_str()
            {
                let origin = format!(
                    "{}://{}{}",
                    parsed.scheme(),
                    host,
                    parsed.port().map(|p| format!(":{p}")).unwrap_or_default()
                );
                headers.push(("Origin".into(), origin));
            }
            headers
        };
        let same_response =
            match send_http_no_redirect(ctx, &method, url, &same_origin, body.clone()).await {
                Ok(response) => response,
                Err(error) => return error,
            };
        let same_len = same_response.body.len();
        let same_status = same_response.status;

        let mut origin_tests: Vec<Value> = Vec::new();
        for origin in &origins {
            let mut headers = form_headers.clone();
            headers.push(("Origin".into(), origin.clone()));
            headers.push(("Referer".into(), format!("{origin}/csrf-probe")));
            let response =
                match send_http_no_redirect(ctx, &method, url, &headers, body.clone()).await {
                    Ok(response) => response,
                    Err(error) => return error,
                };
            let len = response.body.len();
            let rejected = response.status >= 400;
            let path_like = !rejected
                && response.status < 300
                && (same_status >= 400 || len.abs_diff(same_len) <= (same_len / 4).max(64));
            origin_tests.push(json!({
                "origin": origin,
                "status": response.status,
                "body_len": len,
                "same_origin_status": same_status,
                "same_origin_body_len": same_len,
                "rejected": rejected,
                "likely_accepted": path_like,
            }));
            if path_like {
                findings.push(json!({
                    "id": "origin_not_enforced",
                    "severity": "medium",
                    "title": "伪造 Origin 的跨站请求可能被接受",
                    "detail": format!("Origin={origin} 返回 {}（同源 {}），响应长度 {len}/{same_len} 接近", response.status, same_status),
                    "origin": origin,
                }));
            }
        }

        cookies.truncate(20);
        ToolOutcome::ok(
            json!({
                "url": url,
                "method": method,
                "cookies": cookies,
                "forms": forms,
                "origin_tests": origin_tests,
                "baseline": { "status": baseline.status, "body_len": baseline.body.len() },
                "findings": findings,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- open_redirect_probe

pub struct OpenRedirectProbeTool;

#[async_trait]
impl Tool for OpenRedirectProbeTool {
    fn name(&self) -> &str {
        "open_redirect_probe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "open_redirect_probe".into(),
            description: "开放重定向探测：向重定向类参数注入外部 canary 地址的多种编码变体，检查 3xx Location、meta refresh 与 JS 跳转（不跟随重定向）。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "待测 URL" },
                    "param": { "type": "string", "description": "可选：重定向参数名；缺省时自动取 URL 已有参数或常见参数名" },
                    "method": { "type": "string", "description": "默认 GET" },
                    "canary": { "type": "string", "description": "外部 canary 地址（必填，如自有回调域名 https://canary.example/）" },
                    "max_params": { "type": "integer", "description": "自动探测时最多测试的参数个数，默认 6，最大 12" },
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
        let Some(canary) = args
            .get("canary")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|canary| !canary.is_empty())
        else {
            return bad_args("缺少参数 canary：请显式提供可控的外部 canary 地址（如自有回调域名）");
        };
        let canary_host = match reqwest::Url::parse(canary)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_string))
        {
            Some(host) if !host.is_empty() => host,
            _ => return bad_args("canary 不是合法 URL"),
        };
        let max_params = args
            .get("max_params")
            .and_then(Value::as_u64)
            .unwrap_or(6)
            .min(12) as usize;
        let mut params: Vec<String> = Vec::new();
        if let Some(param) = args.get("param").and_then(Value::as_str) {
            params.push(param.to_string());
        } else {
            if let Ok(parsed) = reqwest::Url::parse(url) {
                for (key, _) in parsed.query_pairs() {
                    let key = key.into_owned();
                    if !params.contains(&key) {
                        params.push(key);
                    }
                }
            }
            for name in [
                "next",
                "url",
                "redirect",
                "redirect_uri",
                "return",
                "returnUrl",
                "target",
                "goto",
                "continue",
            ] {
                if params.len() >= max_params {
                    break;
                }
                if !params.contains(&name.to_string()) {
                    params.push(name.to_string());
                }
            }
            params.truncate(max_params);
        }
        let headers = named_session_headers(&args);
        let payloads = vec![
            format!("https://{canary_host}/"),
            format!("//{canary_host}/"),
            format!("/\\{canary_host}/"),
            format!("https%3A%2F%2F{canary_host}%2F"),
        ];
        let refresh_re =
            Regex::new(r#"(?is)<meta[^>]+http-equiv\s*=\s*["']?refresh["']?[^>]*>"#).unwrap();
        let js_re = Regex::new(r"(?is)(location\.(?:href|replace|assign)|window\.location)\s*[=(]")
            .unwrap();

        let mut tests: Vec<Value> = Vec::new();
        let mut findings: Vec<Value> = Vec::new();
        for param in &params {
            for payload in &payloads {
                let Ok((probe_url, body)) = inject_param(url, param, payload, &method) else {
                    return bad_args("url 非法");
                };
                let probe_headers = if body.is_some() {
                    with_content_type(&headers, "application/x-www-form-urlencoded")
                } else {
                    headers.clone()
                };
                let response =
                    match send_http_no_redirect(ctx, &method, &probe_url, &probe_headers, body)
                        .await
                    {
                        Ok(response) => response,
                        Err(error) => return error,
                    };
                let location = response.header("location").unwrap_or("").to_string();
                let text = String::from_utf8_lossy(&response.body).to_string();
                let mut kind: Option<&str> = None;
                if (300..400).contains(&response.status)
                    && location
                        .to_ascii_lowercase()
                        .contains(&canary_host.to_ascii_lowercase())
                {
                    kind = Some("http_redirect");
                } else {
                    let refresh_hit = refresh_re.find_iter(&text).any(|m| {
                        m.as_str()
                            .to_ascii_lowercase()
                            .contains(&canary_host.to_ascii_lowercase())
                    });
                    if refresh_hit {
                        kind = Some("meta_refresh");
                    } else if text
                        .to_ascii_lowercase()
                        .contains(&canary_host.to_ascii_lowercase())
                        && js_re.is_match(&text)
                    {
                        kind = Some("js_redirect");
                    }
                }
                let hit = kind.is_some();
                tests.push(json!({
                    "param": param,
                    "payload": payload,
                    "status": response.status,
                    "location": preview(&location, 200),
                    "redirect_kind": kind,
                    "hit": hit,
                }));
                if let Some(kind) = kind {
                    findings.push(json!({
                        "id": "open_redirect",
                        "severity": "medium",
                        "title": "可能存在开放重定向",
                        "detail": format!("参数 {param} 注入 {payload:?} 后命中 {kind}：Location/正文包含外部主机 {canary_host}"),
                        "param": param,
                        "payload": payload,
                        "kind": kind,
                    }));
                }
            }
        }
        ToolOutcome::ok(
            json!({
                "url": url,
                "method": method,
                "canary_host": canary_host,
                "tested_params": params,
                "tests": tests,
                "findings": findings,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- graphql_probe

const INTROSPECTION_QUERY: &str = "query IntrospectionQuery { __schema { queryType { name } mutationType { name } types { name kind fields { name } } } }";

pub struct GraphqlProbeTool;

#[async_trait]
impl Tool for GraphqlProbeTool {
    fn name(&self) -> &str {
        "graphql_probe"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "graphql_probe".into(),
            description: "GraphQL 端点探测：确认端点可达（__typename），检测 introspection 是否开启、是否暴露 mutation、以及字段建议（Did you mean）。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "GraphQL 端点 URL" },
                    "headers": { "type": "object" },
                    "session_id": { "type": "string" },
                    "skip_introspection": { "type": "boolean", "description": "为 true 时跳过 introspection 查询" }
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
        let headers = with_content_type(&named_session_headers(&args), "application/json");
        let mut findings: Vec<Value> = Vec::new();

        let ping_body = json!({ "query": "{ __typename }" })
            .to_string()
            .into_bytes();
        let ping = match send_http_no_redirect(ctx, "POST", url, &headers, Some(ping_body)).await {
            Ok(response) => response,
            Err(error) => return error,
        };
        let ping_text = String::from_utf8_lossy(&ping.body).to_string();
        let parsed_ping: Option<Value> = serde_json::from_str(&ping_text).ok();
        let graphql_detected = parsed_ping
            .as_ref()
            .map(|value| value.get("data").is_some() || value.get("errors").is_some())
            .unwrap_or(false)
            || ping_text.contains("__typename");

        let mut introspection_enabled = false;
        let mut types_count = 0usize;
        let mut query_fields: Vec<String> = Vec::new();
        let mut mutation_fields: Vec<String> = Vec::new();
        let mut introspection_status = 0u16;
        if graphql_detected && args.get("skip_introspection").and_then(Value::as_bool) != Some(true)
        {
            let body = json!({ "query": INTROSPECTION_QUERY })
                .to_string()
                .into_bytes();
            let response = match send_http_no_redirect(ctx, "POST", url, &headers, Some(body)).await
            {
                Ok(response) => response,
                Err(error) => return error,
            };
            introspection_status = response.status;
            let text = String::from_utf8_lossy(&response.body).to_string();
            if let Ok(parsed) = serde_json::from_str::<Value>(&text)
                && let Some(schema) = parsed.pointer("/data/__schema")
            {
                introspection_enabled = true;
                if let Some(types) = schema.get("types").and_then(Value::as_array) {
                    types_count = types.len();
                    for entry in types {
                        if entry.get("name").and_then(Value::as_str) == Some("Query")
                            || schema
                                .pointer("/queryType/name")
                                .and_then(Value::as_str)
                                .map(|name| entry.get("name").and_then(Value::as_str) == Some(name))
                                .unwrap_or(false)
                        {
                            for field in entry
                                .get("fields")
                                .and_then(Value::as_array)
                                .into_iter()
                                .flatten()
                            {
                                if let Some(name) = field.get("name").and_then(Value::as_str)
                                    && query_fields.len() < 40
                                {
                                    query_fields.push(name.to_string());
                                }
                            }
                        }
                        let mutation_name = schema
                            .pointer("/mutationType/name")
                            .and_then(Value::as_str)
                            .unwrap_or("Mutation");
                        if entry.get("name").and_then(Value::as_str) == Some(mutation_name)
                            || schema.pointer("/mutationType/name").is_none()
                                && entry.get("name").and_then(Value::as_str) == Some("Mutation")
                        {
                            for field in entry
                                .get("fields")
                                .and_then(Value::as_array)
                                .into_iter()
                                .flatten()
                            {
                                if let Some(name) = field.get("name").and_then(Value::as_str)
                                    && mutation_fields.len() < 40
                                {
                                    mutation_fields.push(name.to_string());
                                }
                            }
                        }
                    }
                }
                findings.push(json!({
                    "id": "introspection_enabled",
                    "severity": "medium",
                    "title": "GraphQL introspection 已开启",
                    "detail": format!("暴露 {types_count} 个类型、{} 个 Query 字段、{} 个 Mutation 字段", query_fields.len(), mutation_fields.len()),
                }));
            } else {
                findings.push(json!({
                    "id": "introspection_blocked",
                    "severity": "info",
                    "title": "introspection 未返回 schema",
                    "detail": format!("状态码 {introspection_status}，响应片段: {}", preview(&text, 200)),
                }));
            }
        }

        let mut suggestions_enabled = false;
        if graphql_detected {
            let body = json!({ "query": "{ wchalkUnknownField }" })
                .to_string()
                .into_bytes();
            let response = match send_http_no_redirect(ctx, "POST", url, &headers, Some(body)).await
            {
                Ok(response) => response,
                Err(error) => return error,
            };
            let text = String::from_utf8_lossy(&response.body).to_string();
            suggestions_enabled = text.to_ascii_lowercase().contains("did you mean");
            if suggestions_enabled {
                findings.push(json!({
                    "id": "field_suggestions_enabled",
                    "severity": "info",
                    "title": "字段建议开启",
                    "detail": "错误信息返回 Did you mean，可用于枚举 schema 字段",
                }));
            }
        }

        if !graphql_detected {
            findings.push(json!({
                "id": "graphql_not_detected",
                "severity": "info",
                "title": "未识别为 GraphQL 端点",
                "detail": format!("状态码 {}，响应片段: {}", ping.status, preview(&ping_text, 200)),
            }));
        }

        ToolOutcome::ok(
            json!({
                "url": url,
                "graphql_detected": graphql_detected,
                "ping_status": ping.status,
                "introspection_enabled": introspection_enabled,
                "introspection_status": introspection_status,
                "types_count": types_count,
                "query_fields": query_fields,
                "mutation_fields": mutation_fields,
                "mutations_enabled": !mutation_fields.is_empty(),
                "suggestions_enabled": suggestions_enabled,
                "findings": findings,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- subdomain_takeover

struct TakeoverFingerprint {
    provider: &'static str,
    suffix: &'static str,
    needles: &'static [&'static str],
}

const TAKEOVER_FINGERPRINTS: &[TakeoverFingerprint] = &[
    TakeoverFingerprint {
        provider: "GitHub Pages",
        suffix: "github.io",
        needles: &[
            "there isn't a github pages site here",
            "for root urls (like http://example.com) you must provide an index.html file",
        ],
    },
    TakeoverFingerprint {
        provider: "Heroku",
        suffix: "herokuapp.com",
        needles: &["no such app", "heroku | no such app"],
    },
    TakeoverFingerprint {
        provider: "Heroku",
        suffix: "herokudns.com",
        needles: &["no such app"],
    },
    TakeoverFingerprint {
        provider: "AWS S3",
        suffix: "s3.amazonaws.com",
        needles: &["nosuchbucket", "the specified bucket does not exist"],
    },
    TakeoverFingerprint {
        provider: "AWS CloudFront",
        suffix: "cloudfront.net",
        needles: &["error: the request could not be satisfied"],
    },
    TakeoverFingerprint {
        provider: "Azure App Service",
        suffix: "azurewebsites.net",
        needles: &["error 404 - web app not found", "web app not found"],
    },
    TakeoverFingerprint {
        provider: "Azure Traffic Manager",
        suffix: "trafficmanager.net",
        needles: &["web app not found", "404 web site not found"],
    },
    TakeoverFingerprint {
        provider: "Vercel",
        suffix: "vercel-dns.com",
        needles: &["deployment_not_found", "the deployment could not be found"],
    },
    TakeoverFingerprint {
        provider: "Netlify",
        suffix: "netlify.app",
        needles: &["not found - request id", "page not found"],
    },
    TakeoverFingerprint {
        provider: "Fastly",
        suffix: "fastly.net",
        needles: &["fastly error: unknown domain"],
    },
    TakeoverFingerprint {
        provider: "Surge",
        suffix: "surge.sh",
        needles: &["project not found"],
    },
    TakeoverFingerprint {
        provider: "Read the Docs",
        suffix: "readthedocs.io",
        needles: &["unknown project", "the requested project was not found"],
    },
    TakeoverFingerprint {
        provider: "Tumblr",
        suffix: "tumblr.com",
        needles: &[
            "there's nothing here.",
            "whatever you were looking for doesn't currently exist",
        ],
    },
    TakeoverFingerprint {
        provider: "Zendesk",
        suffix: "zendesk.com",
        needles: &["help center closed"],
    },
    TakeoverFingerprint {
        provider: "Ghost",
        suffix: "ghost.io",
        needles: &["domain error"],
    },
    TakeoverFingerprint {
        provider: "WordPress",
        suffix: "wordpress.com",
        needles: &["do you want to register"],
    },
];

fn takeover_provider(cname: &str) -> Option<&'static TakeoverFingerprint> {
    let lower = cname.to_ascii_lowercase();
    TAKEOVER_FINGERPRINTS
        .iter()
        .find(|item| lower == item.suffix || lower.ends_with(&format!(".{}", item.suffix)))
}

fn takeover_needle(provider: &TakeoverFingerprint, body: &str) -> Option<&'static str> {
    let lower = body.to_ascii_lowercase();
    provider
        .needles
        .iter()
        .find(|needle| lower.contains(**needle))
        .copied()
}

pub struct SubdomainTakeoverTool;

#[async_trait]
impl Tool for SubdomainTakeoverTool {
    fn name(&self) -> &str {
        "subdomain_takeover"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "subdomain_takeover".into(),
            description: "子域接管检测：解析 CNAME 链并匹配常见托管服务指纹（GitHub Pages/Heroku/S3/Azure/Vercel/Netlify 等），再抓取页面确认悬挂记录。".into(),
            parameters: schema(
                json!({
                    "domain": { "type": "string", "description": "单个域名" },
                    "domains": { "type": "array", "items": {"type": "string"}, "description": "域名列表（与 domain 二选一）" },
                    "resolver": { "type": "string", "description": "可选：DNS 服务器 host:port" },
                    "http_check": { "type": "boolean", "description": "是否抓取页面确认指纹，默认 true" }
                }),
                &[],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let mut domains: Vec<String> = string_list(args.get("domains"), 20);
        if let Some(domain) = args.get("domain").and_then(Value::as_str) {
            domains.insert(0, domain.to_string());
        }
        domains.retain(|item| !item.trim().is_empty());
        domains.truncate(20);
        if domains.is_empty() {
            return bad_args("缺少参数 domain 或 domains");
        }
        let cfg = crate::sec_tools::core::net_config_of(ctx);
        let resolver = args
            .get("resolver")
            .and_then(Value::as_str)
            .unwrap_or(&cfg.dns_resolver);
        let timeout = ctx.timeout.min(Duration::from_secs(5));
        let http_check = args
            .get("http_check")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let scope = net::scope_from_env(ctx.env.as_deref());

        let mut results: Vec<Value> = Vec::new();
        let mut findings: Vec<Value> = Vec::new();
        for domain in &domains {
            let domain = domain.trim().trim_end_matches('.');
            if let Err(error) = check_host_scope(domain, None, scope.as_ref()) {
                return ToolOutcome::failed(wc_core::ErrorCode::ScopeViolation, error);
            }
            let mut cname_chain: Vec<String> = Vec::new();
            let mut addresses: Vec<String> = Vec::new();
            let mut lookup_errors: Vec<String> = Vec::new();
            let mut scope_skipped: Vec<String> = Vec::new();
            let mut current = domain.to_string();
            for _ in 0..5 {
                match dns::resolve(&current, 5, resolver, timeout, &ctx.cancel).await {
                    Ok(records) => {
                        let target = records
                            .iter()
                            .find(|record| record.rtype == "CNAME")
                            .map(|record| record.value.trim_end_matches('.').to_string());
                        match target {
                            Some(next) if !cname_chain.contains(&next) => {
                                cname_chain.push(next.clone());
                                // 只记录 CNAME 目标，不对范围外主机继续发 DNS 查询
                                if check_host_scope(&next, None, scope.as_ref()).is_err() {
                                    scope_skipped.push(next);
                                    break;
                                }
                                current = next;
                            }
                            _ => break,
                        }
                    }
                    Err(error) => {
                        lookup_errors.push(error);
                        break;
                    }
                }
            }
            let final_host = cname_chain
                .last()
                .cloned()
                .unwrap_or_else(|| domain.to_string());
            if check_host_scope(&final_host, None, scope.as_ref()).is_ok() {
                match dns::resolve(&final_host, 1, resolver, timeout, &ctx.cancel).await {
                    Ok(records) => {
                        for record in records {
                            if record.rtype == "A" && !addresses.contains(&record.value) {
                                addresses.push(record.value);
                            }
                        }
                    }
                    Err(error) => lookup_errors.push(error),
                }
            } else if !scope_skipped.contains(&final_host) {
                scope_skipped.push(final_host);
            }

            let provider = cname_chain
                .iter()
                .rev()
                .find_map(|item| takeover_provider(item));
            let mut http_status: Option<u16> = None;
            let mut matched_needle: Option<&'static str> = None;
            if let Some(provider) = provider
                && http_check
            {
                for scheme in ["http", "https"] {
                    let url = format!("{scheme}://{domain}/");
                    match send_http_no_redirect(ctx, "GET", &url, &[], None).await {
                        Ok(response) => {
                            http_status = Some(response.status);
                            let body = String::from_utf8_lossy(&response.body).to_string();
                            if let Some(needle) = takeover_needle(provider, &body) {
                                matched_needle = Some(needle);
                            }
                            break;
                        }
                        Err(error) => {
                            if error.error_code == Some(wc_core::ErrorCode::ScopeViolation) {
                                return error;
                            }
                        }
                    }
                }
            }
            let takeover_likely = provider.is_some() && matched_needle.is_some();
            if takeover_likely {
                findings.push(json!({
                    "id": "subdomain_takeover",
                    "severity": "high",
                    "title": "子域可能可被接管",
                    "detail": format!("{domain} CNAME 指向 {} 且响应命中指纹 {:?}", provider.map(|p| p.suffix).unwrap_or(""), matched_needle.unwrap_or("")),
                    "domain": domain,
                    "provider": provider.map(|p| p.provider).unwrap_or(""),
                }));
            } else if provider.is_some() {
                findings.push(json!({
                    "id": "dangling_cname",
                    "severity": "low",
                    "title": "存在指向托管服务的悬挂 CNAME",
                    "detail": format!("{domain} 指向 {}（{}），但未抓到接管指纹，需人工复核", provider.map(|p| p.provider).unwrap_or(""), provider.map(|p| p.suffix).unwrap_or("")),
                    "domain": domain,
                    "provider": provider.map(|p| p.provider).unwrap_or(""),
                }));
            }
            results.push(json!({
                "domain": domain,
                "cname_chain": cname_chain,
                "addresses": addresses,
                "provider": provider.map(|p| p.provider).unwrap_or(""),
                "http_status": http_status,
                "matched_needle": matched_needle,
                "takeover_likely": takeover_likely,
                "errors": lookup_errors,
                "scope_skipped": scope_skipped,
            }));
        }
        ToolOutcome::ok(
            json!({
                "results": results,
                "findings": findings,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- dns_zone_transfer

pub struct DnsZoneTransferTool;

#[async_trait]
impl Tool for DnsZoneTransferTool {
    fn name(&self) -> &str {
        "dns_zone_transfer"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "dns_zone_transfer".into(),
            description: "DNS 区域传送（AXFR）检测：解析域名 NS 记录并逐个尝试 TCP 53 区域传送，确认是否错误放开全量区域数据。".into(),
            parameters: schema(
                json!({
                    "domain": { "type": "string", "description": "要测试的域名" },
                    "nameservers": { "type": "array", "items": {"type": "string"}, "description": "可选：指定 NS 主机名或 host:port，缺省自动解析 NS" },
                    "resolver": { "type": "string", "description": "可选：DNS 服务器 host:port" }
                }),
                &["domain"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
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
        let cfg = crate::sec_tools::core::net_config_of(ctx);
        let resolver = args
            .get("resolver")
            .and_then(Value::as_str)
            .unwrap_or(&cfg.dns_resolver);
        let timeout = ctx.timeout.min(Duration::from_secs(5));
        let mut nameservers = string_list(args.get("nameservers"), 8);
        if nameservers.is_empty() {
            match dns::resolve(domain, 2, resolver, timeout, &ctx.cancel).await {
                Ok(records) => {
                    nameservers.extend(
                        records
                            .into_iter()
                            .filter(|record| record.rtype == "NS")
                            .map(|record| record.value.trim_end_matches('.').to_string()),
                    );
                }
                Err(error) => {
                    return net_error(format!("NS 记录解析失败: {error}"));
                }
            }
        }
        nameservers.retain(|item| !item.trim().is_empty());
        nameservers.truncate(8);
        if nameservers.is_empty() {
            return net_error("未找到可用的 NS 记录");
        }

        let mut results: Vec<Value> = Vec::new();
        let mut findings: Vec<Value> = Vec::new();
        for ns in &nameservers {
            let (host, port) = match ns.rsplit_once(':') {
                Some((host, port))
                    if port.chars().all(|ch| ch.is_ascii_digit()) && !port.is_empty() =>
                {
                    (host.to_string(), port.parse::<u16>().unwrap_or(53))
                }
                _ => (ns.clone(), 53u16),
            };
            if let Err(error) = check_host_scope(&host, Some(port), scope.as_ref()) {
                results.push(json!({
                    "nameserver": ns,
                    "address": Value::Null,
                    "status": "out_of_scope",
                    "error": error,
                    "records_count": 0,
                }));
                continue;
            }
            let address = if host.parse::<std::net::IpAddr>().is_ok() {
                host.clone()
            } else {
                match dns::resolve(&host, 1, resolver, timeout, &ctx.cancel).await {
                    Ok(records) => records
                        .into_iter()
                        .find(|record| record.rtype == "A")
                        .map(|record| record.value)
                        .unwrap_or_default(),
                    Err(_) => String::new(),
                }
            };
            if address.is_empty() {
                results.push(json!({
                    "nameserver": ns,
                    "address": Value::Null,
                    "status": "unresolved",
                    "records_count": 0,
                }));
                continue;
            }
            if let Err(error) = check_host_scope(&address, Some(port), scope.as_ref()) {
                results.push(json!({
                    "nameserver": ns,
                    "address": address,
                    "status": "out_of_scope",
                    "error": error,
                    "records_count": 0,
                }));
                continue;
            }
            let endpoint = format!("{address}:{port}");
            match dns::zone_transfer(domain, &endpoint, timeout, &ctx.cancel).await {
                Ok(records) => {
                    let transferred = !records.is_empty();
                    results.push(json!({
                        "nameserver": ns,
                        "address": address,
                        "status": if transferred { "transferred" } else { "empty" },
                        "records_count": records.len(),
                        "records": records.iter().take(30).collect::<Vec<_>>(),
                    }));
                    if transferred {
                        findings.push(json!({
                            "id": "zone_transfer_allowed",
                            "severity": "high",
                            "title": "DNS 区域传送被放行（AXFR）",
                            "detail": format!("{} ({}) 允许传送 {domain}，返回 {} 条记录", ns, endpoint, records.len()),
                            "nameserver": ns,
                        }));
                    }
                }
                Err(error) => {
                    results.push(json!({
                        "nameserver": ns,
                        "address": address,
                        "status": "refused_or_error",
                        "error": error,
                        "records_count": 0,
                    }));
                }
            }
        }
        ToolOutcome::ok(
            json!({
                "domain": domain,
                "results": results,
                "findings": findings,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- waf_detect

const WAF_PROBES: &[(&str, &str)] = &[
    ("sqli", "1' OR '1'='1"),
    ("xss", "<script>wchalk()</script>"),
    ("traversal", "../../../../etc/passwd"),
    ("rce", ";id"),
    ("ssti", "${7*7}"),
];

fn waf_vendor_from_headers(headers: &[(String, String)]) -> Vec<&'static str> {
    let mut vendors: Vec<&'static str> = Vec::new();
    let mut push = |vendor: &'static str| {
        if !vendors.contains(&vendor) {
            vendors.push(vendor);
        }
    };
    for (name, value) in headers {
        let lower_name = name.to_ascii_lowercase();
        let lower_value = value.to_ascii_lowercase();
        if lower_name == "cf-ray" || lower_value.contains("cloudflare") {
            push("Cloudflare");
        }
        if lower_name.starts_with("x-sucuri") {
            push("Sucuri");
        }
        if lower_name.starts_with("x-akamai") || lower_value.contains("akamai") {
            push("Akamai");
        }
        if lower_name == "x-amz-cf-id" || lower_name == "x-amzn-errortype" {
            push("AWS");
        }
        if lower_name == "x-iinfo" || lower_name == "x-cdn" && lower_value.contains("incapsula") {
            push("Imperva Incapsula");
        }
        if lower_name == "x-wa-info"
            || lower_value.contains("bigip")
            || lower_value.contains("f5 networks")
        {
            push("F5 BIG-IP ASM");
        }
        if lower_value.contains("safedog") || lower_value.contains("yunsuo") {
            push("安全狗");
        }
        if lower_value.contains("mod_security") || lower_value.contains("modsecurity") {
            push("ModSecurity");
        }
        if lower_name == "server" && lower_value.contains("squid") {
            push("Squid");
        }
        if lower_name == "x-powered-by" && lower_value.contains("barracuda") {
            push("Barracuda");
        }
        if lower_name == "x-waf-status" || lower_name == "x-waf-event-info" {
            push("WAF");
        }
    }
    vendors
}

fn waf_block_keywords(body: &str) -> Option<&'static str> {
    let lower = body.to_ascii_lowercase();
    const KEYWORDS: &[(&str, &str)] = &[
        ("attention required! | cloudflare", "Cloudflare block page"),
        ("cloudflare ray id", "Cloudflare Ray ID"),
        ("the requested url was rejected", "F5 BIG-IP block page"),
        ("request blocked", "generic WAF block page"),
        ("web application firewall", "WAF block page"),
        ("access denied", "access denied page"),
        ("被安全狗拦截", "安全狗拦截页"),
        ("您的请求带有不合法参数", "WAF 拦截页"),
        ("illegal request", "illegal request block page"),
    ];
    KEYWORDS
        .iter()
        .find(|(needle, _)| lower.contains(needle))
        .map(|(_, label)| *label)
}

pub struct WafDetectTool;

#[async_trait]
impl Tool for WafDetectTool {
    fn name(&self) -> &str {
        "waf_detect"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "waf_detect".into(),
            description: "WAF 识别：发送无害攻击特征探针并对比基线响应，按响应头/拦截页指纹识别 Cloudflare/Akamai/ModSecurity/F5/安全狗等 WAF，并报告是否发生拦截。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "待测 URL" },
                    "method": { "type": "string", "description": "默认 GET" },
                    "param": { "type": "string", "description": "探测参数名，默认 wchalk" },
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
        let param = args
            .get("param")
            .and_then(Value::as_str)
            .unwrap_or("wchalk");
        let base_headers = named_session_headers(&args);

        let Ok((baseline_url, baseline_body)) = inject_param(url, param, "wchalk1", &method) else {
            return bad_args("url 非法");
        };
        let baseline_headers = if baseline_body.is_some() {
            with_content_type(&base_headers, "application/x-www-form-urlencoded")
        } else {
            base_headers.clone()
        };
        let baseline = match send_http_no_redirect(
            ctx,
            &method,
            &baseline_url,
            &baseline_headers,
            baseline_body,
        )
        .await
        {
            Ok(response) => response,
            Err(error) => return error,
        };
        let mut vendors: Vec<&'static str> = waf_vendor_from_headers(&baseline.headers);

        let mut probes: Vec<Value> = Vec::new();
        let mut findings: Vec<Value> = Vec::new();
        let mut blocked_count = 0usize;
        for (kind, payload) in WAF_PROBES {
            let Ok((probe_url, body)) = inject_param(url, param, payload, &method) else {
                return bad_args("url 非法");
            };
            let headers = if body.is_some() {
                with_content_type(&base_headers, "application/x-www-form-urlencoded")
            } else {
                base_headers.clone()
            };
            let response =
                match send_http_no_redirect(ctx, &method, &probe_url, &headers, body).await {
                    Ok(response) => response,
                    Err(error) => return error,
                };
            let text = String::from_utf8_lossy(&response.body).to_string();
            for vendor in waf_vendor_from_headers(&response.headers) {
                if !vendors.contains(&vendor) {
                    vendors.push(vendor);
                }
            }
            let keyword = waf_block_keywords(&text);
            let status_blocked = matches!(response.status, 403 | 406 | 412 | 419 | 429 | 501 | 999);
            let body_changed = response.body.len() + 64 < baseline.body.len();
            let blocked = status_blocked || keyword.is_some();
            if blocked {
                blocked_count += 1;
            }
            probes.push(json!({
                "kind": kind,
                "payload": payload,
                "status": response.status,
                "body_len": response.body.len(),
                "blocked": blocked,
                "block_keyword": keyword,
                "body_changed": body_changed,
                "body_preview": preview(&text, 160),
            }));
        }

        let detected = !vendors.is_empty() || blocked_count > 0;
        if !vendors.is_empty() {
            findings.push(json!({
                "id": "waf_vendor_detected",
                "severity": "info",
                "title": "识别到 WAF/防护设备指纹",
                "detail": format!("命中指纹: {}", vendors.join(", ")),
                "vendors": vendors,
            }));
        }
        if blocked_count > 0 {
            findings.push(json!({
                "id": "waf_blocks_payloads",
                "severity": "low",
                "title": "攻击特征探针被拦截",
                "detail": format!("{} 个探针被拦截（状态码/拦截页），说明存在 WAF 或输入过滤", blocked_count),
                "blocked_probes": blocked_count,
            }));
        }

        ToolOutcome::ok(
            json!({
                "url": url,
                "detected": detected,
                "vendors": vendors,
                "baseline": {
                    "status": baseline.status,
                    "body_len": baseline.body.len(),
                },
                "probes": probes,
                "findings": findings,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- http_method_audit

pub struct HttpMethodAuditTool;

#[async_trait]
impl Tool for HttpMethodAuditTool {
    fn name(&self) -> &str {
        "http_method_audit"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "http_method_audit".into(),
            description: "HTTP 方法审计：发送 OPTIONS 读取 Allow 头，逐个探测方法可达性，标记 TRACE 开启与 PUT/DELETE/PATCH 被接受等风险。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "待测 URL" },
                    "methods": { "type": "array", "items": {"type": "string"}, "description": "可选：自定义方法列表，默认 GET/POST/PUT/DELETE/PATCH/OPTIONS/TRACE/HEAD" },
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
        let headers = named_session_headers(&args);
        let mut methods = string_list(args.get("methods"), 12);
        if methods.is_empty() {
            methods = vec![
                "GET".into(),
                "POST".into(),
                "PUT".into(),
                "DELETE".into(),
                "PATCH".into(),
                "OPTIONS".into(),
                "TRACE".into(),
                "HEAD".into(),
            ];
        }
        let methods: Vec<String> = methods
            .into_iter()
            .map(|method| method.to_ascii_uppercase())
            .collect();

        let options_response =
            match send_http_no_redirect(ctx, "OPTIONS", url, &headers, None).await {
                Ok(response) => response,
                Err(error) => return error,
            };
        let allow = options_response
            .header("allow")
            .unwrap_or("")
            .split(',')
            .map(|item| item.trim().to_ascii_uppercase())
            .filter(|item| !item.is_empty())
            .collect::<Vec<_>>();

        let mut results: Vec<Value> = Vec::new();
        let mut findings: Vec<Value> = Vec::new();
        for method in &methods {
            let response = match send_http_no_redirect(ctx, method, url, &headers, None).await {
                Ok(response) => response,
                Err(error) => {
                    results.push(json!({
                        "method": method,
                        "status": Value::Null,
                        "error": preview(&error.output, 160),
                    }));
                    continue;
                }
            };
            let text = String::from_utf8_lossy(&response.body).to_string();
            let accepted = (200..300).contains(&response.status);
            let trace_echo =
                method == "TRACE" && accepted && text.to_ascii_uppercase().contains("TRACE ");
            results.push(json!({
                "method": method,
                "status": response.status,
                "accepted": accepted,
                "allow": response.header("allow").unwrap_or(""),
                "server": response.header("server").unwrap_or(""),
                "body_len": response.body.len(),
                "trace_echo": trace_echo,
            }));
            match method.as_str() {
                "TRACE" if accepted => findings.push(json!({
                    "id": "trace_enabled",
                    "severity": "medium",
                    "title": "TRACE 方法开启",
                    "detail": format!("TRACE 返回 {}（echo={trace_echo}），可能被用于跨站追踪/绕过 HttpOnly", response.status),
                    "method": "TRACE",
                })),
                "PUT" | "DELETE" | "PATCH" | "PROPFIND" | "MOVE" | "COPY" if accepted => {
                    findings.push(json!({
                        "id": "dangerous_method_allowed",
                        "severity": "medium",
                        "title": "危险 HTTP 方法被接受",
                        "detail": format!("{method} 返回 {}，需确认该端点是否应允许写操作", response.status),
                        "method": method,
                    }))
                }
                _ => {}
            }
        }
        let advertised_dangerous: Vec<&String> = allow
            .iter()
            .filter(|method| matches!(method.as_str(), "TRACE" | "PUT" | "DELETE" | "CONNECT"))
            .collect();
        if !advertised_dangerous.is_empty() {
            findings.push(json!({
                "id": "allow_header_dangerous_methods",
                "severity": "info",
                "title": "Allow 头声明危险方法",
                "detail": format!("OPTIONS Allow 包含: {}", advertised_dangerous.iter().map(|m| m.as_str()).collect::<Vec<_>>().join(", ")),
            }));
        }
        if !allow.is_empty() {
            findings.push(json!({
                "id": "allow_header",
                "severity": "info",
                "title": "OPTIONS Allow 头",
                "detail": allow.join(", "),
            }));
        }

        ToolOutcome::ok(
            json!({
                "url": url,
                "options": {
                    "status": options_response.status,
                    "allow": allow,
                },
                "results": results,
                "findings": findings,
            })
            .to_string(),
        )
    }
}

pub fn all_p5_tools() -> Vec<std::sync::Arc<dyn Tool>> {
    vec![
        std::sync::Arc::new(JwtAuditTool),
        std::sync::Arc::new(CsrfAuditTool),
        std::sync::Arc::new(OpenRedirectProbeTool),
        std::sync::Arc::new(GraphqlProbeTool),
        std::sync::Arc::new(SubdomainTakeoverTool),
        std::sync::Arc::new(DnsZoneTransferTool),
        std::sync::Arc::new(WafDetectTool),
        std::sync::Arc::new(HttpMethodAuditTool),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sec_tools::p4_basic::percent_encode;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
                        match tokio::time::timeout(Duration::from_millis(40), stream.read(&mut buf))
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
                                            lower.strip_prefix("content-length:").and_then(
                                                |value| value.trim().parse::<usize>().ok(),
                                            )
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

    fn ctx() -> ToolContext {
        ToolContext::new(".")
    }

    fn ok_json(outcome: &ToolOutcome) -> Value {
        serde_json::from_str(&outcome.output).expect("output 应为 JSON")
    }

    #[test]
    fn b64url_roundtrip_and_hmac_vectors() {
        assert_eq!(b64url_encode(b"{\"alg\":\"none\"}"), "eyJhbGciOiJub25lIn0");
        assert_eq!(
            b64url_decode("eyJhbGciOiJub25lIn0").unwrap(),
            b"{\"alg\":\"none\"}"
        );
        // RFC 7515 A.1 HS256 示例向量
        let key = b64url_decode("AyM1SysPpbyDfgZld3umj1qzKObwVMkoqQ-EstJQLr_T-1qS0gZH75aKtMN3Yj0iPS4hcgUuTwjAzZr1Z9CAow").unwrap();
        let signing_input = "eyJ0eXAiOiJKV1QiLA0KICJhbGciOiJIUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ";
        let signature = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert!(matches_hmac_signature(
            "HS256",
            &key,
            signing_input,
            signature
        ));
        assert!(!matches_hmac_signature(
            "HS256",
            b"wrong",
            signing_input,
            signature
        ));
    }

    #[tokio::test]
    async fn jwt_audit_flags_alg_none_and_weak_secret() {
        let token = format!(
            "{}.{}.",
            b64url_encode(br#"{"alg":"none","typ":"JWT"}"#),
            b64url_encode(br#"{"sub":"admin"}"#)
        );
        let outcome = JwtAuditTool.call(&ctx(), json!({ "token": token })).await;
        let body = ok_json(&outcome);
        let ids: Vec<_> = body["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str))
            .collect();
        assert!(ids.contains(&"alg_none"));
        assert!(ids.contains(&"missing_exp"));

        let header = b64url_encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = b64url_encode(br#"{"sub":"admin","exp":9999999999}"#);
        let signing_input = format!("{header}.{payload}");
        let sig = b64url_encode(&hmac_with(b"secret", signing_input.as_bytes(), 64, sha256));
        let outcome = JwtAuditTool
            .call(&ctx(), json!({ "token": format!("{signing_input}.{sig}") }))
            .await;
        let body = ok_json(&outcome);
        assert_eq!(body["weak_secret"], "secret");
        assert!(
            body["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["id"] == "weak_hmac_secret")
        );
    }

    #[tokio::test]
    async fn csrf_audit_reports_missing_token_and_origin() {
        let base = spawn_http(|request| {
            let line = request.lines().next().unwrap_or("");
            if line.starts_with("GET ") {
                (
                    200,
                    vec![(
                        "Set-Cookie".into(),
                        "sid=abc; Path=/; HttpOnly".into(),
                    )],
                    r#"<form method="post" action="/transfer"><input name="to"><input name="amount"></form>"#.into(),
                )
            } else {
                (200, vec![], "ok".into())
            }
        })
        .await;
        let outcome = CsrfAuditTool
            .call(&ctx(), json!({ "url": format!("{base}/transfer") }))
            .await;
        let body = ok_json(&outcome);
        let ids: Vec<_> = body["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str))
            .collect();
        assert!(ids.contains(&"form_missing_csrf_token"));
        assert!(ids.contains(&"cookie_samesite_missing"));
        assert!(ids.contains(&"origin_not_enforced"));
        assert_eq!(body["forms"][0]["method"], "POST");
    }

    #[tokio::test]
    async fn open_redirect_probe_detects_location_and_meta_refresh() {
        let base = spawn_http(|request| {
            let line = request.lines().next().unwrap_or("");
            if line.contains("next=https://wchalk-oob.example")
                || line.contains("next=https%3A%2F%2Fwchalk-oob.example")
            {
                (
                    302,
                    vec![("Location".into(), "https://wchalk-oob.example/".into())],
                    String::new(),
                )
            } else if line.contains("next=%2F%2F") || line.contains("next=//") {
                (
                    200,
                    vec![],
                    r#"<meta http-equiv="refresh" content="0;url=https://wchalk-oob.example/">"#
                        .into(),
                )
            } else {
                (200, vec![], "home".into())
            }
        })
        .await;
        let outcome = OpenRedirectProbeTool
            .call(
                &ctx(),
                json!({
                    "url": format!("{base}/jump"),
                    "param": "next",
                    "canary": "https://wchalk-oob.example/"
                }),
            )
            .await;
        let body = ok_json(&outcome);
        let kinds: Vec<_> = body["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item.get("kind").and_then(Value::as_str))
            .collect();
        assert!(kinds.contains(&"http_redirect"), "findings: {body}");
        assert!(kinds.contains(&"meta_refresh"), "findings: {body}");
    }

    #[tokio::test]
    async fn open_redirect_probe_requires_explicit_canary() {
        let outcome = OpenRedirectProbeTool
            .call(&ctx(), json!({ "url": "http://127.0.0.1:1/jump", "param": "next" }))
            .await;
        assert_eq!(outcome.status, crate::ToolStatus::Failed);
        assert!(outcome.output.contains("canary"), "{}", outcome.output);
    }

    #[tokio::test]
    async fn no_redirect_keeps_body_for_3xx_without_location() {
        let base = spawn_http(|_| {
            (
                302,
                vec![],
                r#"<meta http-equiv="refresh" content="0;url=https://wchalk-oob.example/">"#.into(),
            )
        })
        .await;
        let outcome = OpenRedirectProbeTool
            .call(
                &ctx(),
                json!({
                    "url": format!("{base}/jump"),
                    "param": "next",
                    "canary": "https://wchalk-oob.example/"
                }),
            )
            .await;
        let body = ok_json(&outcome);
        assert!(
            body["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["kind"] == "meta_refresh"),
            "findings: {body}"
        );
    }

    #[tokio::test]
    async fn graphql_probe_detects_introspection_and_mutations() {
        let base = spawn_http(|request| {
            if request.contains("__schema") {
                (
                    200,
                    vec![],
                    json!({"data":{"__schema":{
                        "queryType":{"name":"Query"},
                        "mutationType":{"name":"Mutation"},
                        "types":[
                            {"name":"Query","kind":"OBJECT","fields":[{"name":"user"},{"name":"users"}]},
                            {"name":"Mutation","kind":"OBJECT","fields":[{"name":"deleteUser"}]}
                        ]
                    }}})
                    .to_string(),
                )
            } else if request.contains("wchalkUnknownField") {
                (
                    200,
                    vec![],
                    json!({"errors":[{"message":"Cannot query field \"wchalkUnknownField\". Did you mean \"user\"?"}]}).to_string(),
                )
            } else {
                (200, vec![], json!({"data":{"__typename":"Query"}}).to_string())
            }
        })
        .await;
        let outcome = GraphqlProbeTool
            .call(&ctx(), json!({ "url": format!("{base}/graphql") }))
            .await;
        let body = ok_json(&outcome);
        assert_eq!(body["graphql_detected"], true);
        assert_eq!(body["introspection_enabled"], true);
        assert_eq!(body["mutations_enabled"], true);
        assert_eq!(body["suggestions_enabled"], true);
        assert_eq!(body["types_count"], 2);
        assert_eq!(body["query_fields"], json!(["user", "users"]));
        assert_eq!(body["mutation_fields"], json!(["deleteUser"]));
    }

    #[tokio::test]
    async fn waf_detect_identifies_cloudflare_and_block() {
        let base = spawn_http(|request| {
            let line = request.lines().next().unwrap_or("");
            if line.contains("wchalk1") {
                (
                    200,
                    vec![("Server".into(), "cloudflare".into())],
                    "hello".into(),
                )
            } else {
                (
                    403,
                    vec![
                        ("Server".into(), "cloudflare".into()),
                        ("CF-RAY".into(), "12345".into()),
                    ],
                    "Attention Required! | Cloudflare".into(),
                )
            }
        })
        .await;
        let outcome = WafDetectTool
            .call(&ctx(), json!({ "url": format!("{base}/search") }))
            .await;
        let body = ok_json(&outcome);
        assert_eq!(body["detected"], true);
        assert!(
            body["vendors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item == "Cloudflare")
        );
        assert!(
            body["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["id"] == "waf_blocks_payloads")
        );
    }

    #[tokio::test]
    async fn http_method_audit_flags_trace_and_put() {
        let base = spawn_http(|request| {
            let line = request.lines().next().unwrap_or("");
            let method = line.split(' ').next().unwrap_or("");
            match method {
                "OPTIONS" => (
                    200,
                    vec![("Allow".into(), "GET,PUT,TRACE".into())],
                    String::new(),
                ),
                "TRACE" => (200, vec![], "TRACE / HTTP/1.1".into()),
                "PUT" => (201, vec![], String::new()),
                _ => (405, vec![], "not allowed".into()),
            }
        })
        .await;
        let outcome = HttpMethodAuditTool
            .call(&ctx(), json!({ "url": format!("{base}/item") }))
            .await;
        let body = ok_json(&outcome);
        let ids: Vec<_> = body["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str))
            .collect();
        assert!(ids.contains(&"trace_enabled"), "findings: {body}");
        assert!(ids.contains(&"dangerous_method_allowed"));
        assert!(ids.contains(&"allow_header_dangerous_methods"));
        assert_eq!(body["options"]["status"], 200);
        assert_eq!(body["options"]["allow"], json!(["GET", "PUT", "TRACE"]));
    }

    #[test]
    fn takeover_fingerprints_match_providers() {
        let github = takeover_provider("foo.github.io").unwrap();
        assert_eq!(github.provider, "GitHub Pages");
        assert!(
            takeover_needle(github, "<h1>There isn't a GitHub Pages site here.</h1>").is_some()
        );
        let heroku = takeover_provider("app.herokuapp.com").unwrap();
        assert_eq!(heroku.provider, "Heroku");
        assert!(takeover_provider("example.com").is_none());
        let s3 = takeover_provider("bucket.s3.amazonaws.com").unwrap();
        assert!(takeover_needle(s3, "<Code>NoSuchBucket</Code>").is_some());
    }

    #[tokio::test]
    async fn zone_transfer_rejects_bad_args() {
        let outcome = DnsZoneTransferTool.call(&ctx(), json!({})).await;
        assert!(outcome.error_code.is_some());
    }

    #[test]
    fn cookies_and_forms_parsing() {
        let cookie = parse_cookie("sid=abc; Path=/; Secure; HttpOnly; SameSite=Lax");
        assert_eq!(cookie["name"], "sid");
        assert_eq!(cookie["secure"], true);
        assert_eq!(cookie["http_only"], true);
        assert_eq!(cookie["same_site"], "lax");
        let forms = forms_of(
            r#"<form method="post" action="/x"><input type="hidden" name="csrf_token" value="t"></form>"#,
        );
        assert_eq!(forms[0]["token_fields"], json!(["csrf_token"]));
        assert_eq!(percent_encode("a b"), "a%20b");
        let _ = form_encode(&[("a".into(), "1".into())]);
    }
}
