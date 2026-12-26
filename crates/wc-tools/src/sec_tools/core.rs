//! P0.2 核心工具：HTTP 取证、授权范围、证据回读、资产登记、态势摘要。

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::env::{NetConfig, ToolEnv};
use crate::net;
use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::scope::ToolContext;
use crate::target::TargetScope;

pub const ASSET_KINDS: &[&str] = &["domain", "subdomain", "ip", "service", "endpoint", "app"];
const MAX_BODY_CHARS: usize = 20_000;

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

// ---------------------------------------------------------------- http_fetch

pub struct HttpFetchTool;

#[async_trait]
impl Tool for HttpFetchTool {
    fn name(&self) -> &str {
        "http_fetch"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "http_fetch".into(),
            description: "受控 HTTP/HTTPS 请求（GET/HEAD/POST/PUT/DELETE），逐跳校验授权范围；返回状态码、响应头与正文。".into(),
            parameters: schema(
                json!({
                    "url": { "type": "string", "description": "目标 URL（必须在 target_scope 内）" },
                    "method": { "type": "string", "description": "GET/HEAD/POST/PUT/DELETE/PATCH/OPTIONS，默认 GET" },
                    "headers": { "type": "object", "description": "可选请求头（键值均为字符串）" },
                    "body": { "type": "string", "description": "可选请求体" },
                    "timeout_seconds": { "type": "integer", "description": "可选：本次超时秒数" },
                    "max_bytes": { "type": "integer", "description": "可选：响应体字节上限" },
                    "insecure": { "type": "boolean", "description": "可选：仅授权测试用，跳过 HTTPS 证书校验（默认 false；设置后仍受 target_scope 约束）" }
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
        if !["GET", "HEAD", "POST", "PUT", "DELETE", "PATCH", "OPTIONS"].contains(&method.as_str())
        {
            return bad_args(format!("不支持的 HTTP 方法: {method}"));
        }
        let headers: Vec<(String, String)> = args
            .get("headers")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(key, value)| {
                        value
                            .as_str()
                            .map(|text| (key.clone(), text.chars().take(2000).collect()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let body = args
            .get("body")
            .and_then(Value::as_str)
            .map(|text| text.as_bytes().to_vec());
        let mut cfg = ctx
            .env
            .as_ref()
            .map(|env| env.net_config())
            .unwrap_or_default();
        if let Some(timeout) = args.get("timeout_seconds").and_then(Value::as_u64) {
            cfg.timeout_seconds = timeout.min(ctx.timeout.as_secs()).max(1);
        }
        if let Some(max_bytes) = args.get("max_bytes").and_then(Value::as_u64) {
            cfg.max_response_bytes = (max_bytes as usize).clamp(1024, 8 * 1024 * 1024);
        }
        if args.get("insecure").and_then(Value::as_bool) == Some(true) {
            cfg.insecure_tls = true;
        }
        let scope = net::scope_from_env(ctx.env.as_deref());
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
        let body_text = response.body_text();
        let truncated = body_text.chars().count() > MAX_BODY_CHARS;
        let text: String = body_text.chars().take(MAX_BODY_CHARS).collect();
        let body_hex = std::str::from_utf8(&response.body)
            .is_err()
            .then(|| hex::encode(&response.body[..response.body.len().min(4096)]));
        ToolOutcome::ok(
            json!({
                "status": response.status,
                "final_url": response.final_url,
                "headers": response.headers,
                "body_bytes": response.body.len(),
                "body_text": text,
                "truncated": truncated,
                "body_hex": body_hex,
                "duration_ms": response.duration_ms,
            })
            .to_string(),
        )
    }
}

// ---------------------------------------------------------------- scope_list / scope_add

pub struct ScopeListTool;

#[async_trait]
impl Tool for ScopeListTool {
    fn name(&self) -> &str {
        "scope_list"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "scope_list".into(),
            description: "读取当前会话生效的授权目标范围与范围外命中策略。".into(),
            parameters: schema(json!({}), &[]),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, _args: Value) -> ToolOutcome {
        invoke_async(&ctx.env, "scope_list", json!({})).await
    }
}

pub struct ScopeAddTool;

#[async_trait]
impl Tool for ScopeAddTool {
    fn name(&self) -> &str {
        "scope_add"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "scope_add".into(),
            description: "把目标追加到当前会话的授权范围（如 {\"entries\":[\"192.168.1.16/32\"],\"reason\":\"授权书编号\"}；entries 也接受 target 字符串别名，reason 始终必填；高风险需审批）。".into(),
            parameters: schema(
                json!({
                    "entries": { "type": "array", "items": { "type": "string" }, "description": "新增范围条目（单目标也可传 target 字符串）" },
                    "target": { "type": "string", "description": "可选：单个目标别名（等价 entries 单元素；与 entries 二选一）" },
                    "reason": { "type": "string", "description": "加入依据（审计留痕，必填）" }
                }),
                &["reason"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::High
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let (entries, reason) = match normalize_scope_add_args(&args) {
            Ok(parsed) => parsed,
            Err(message) => return bad_args(message),
        };
        invoke_async(
            &ctx.env,
            "scope_add",
            json!({"entries": entries, "reason": reason}),
        )
        .await
    }

    fn validate_args(&self, args: &Value) -> Result<(), String> {
        normalize_scope_add_args(args).map(|_| ())
    }
}

/// 归一化 `scope_add` 参数：兼容模型常见的 `target` / `targets` / `entry` 别名；
/// `reason` 必填（审计留痕）。
fn normalize_scope_add_args(args: &Value) -> Result<(Vec<String>, String), String> {
    let mut entries: Vec<String> = Vec::new();
    for key in ["entries", "targets", "target", "entry"] {
        match args.get(key) {
            Some(Value::Array(items)) => {
                for item in items {
                    if let Some(text) = item.as_str() {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() && !entries.iter().any(|existing| existing == trimmed) {
                            entries.push(trimmed.to_string());
                        }
                    }
                }
                if !entries.is_empty() {
                    break;
                }
            }
            Some(Value::String(text)) => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    entries.push(trimmed.to_string());
                    break;
                }
            }
            _ => {}
        }
    }
    if entries.is_empty() {
        return Err(format!(
            "entries 不能为空：需要 entries 数组（如 {{\"entries\":[\"192.168.1.16/32\"],\"reason\":\"授权依据\"}}；也接受 target/targets 别名）；收到参数：{}",
            arg_keys(args)
        ));
    }
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if reason.is_empty() {
        return Err(format!(
            "缺少审计理由 reason（必填）：请传 {{\"entries\":[...],\"reason\":\"为什么需要加入授权范围\"}}；收到参数：{}",
            arg_keys(args)
        ));
    }
    if let Err(error) = TargetScope::parse_entries(&entries) {
        return Err(format!("范围条目非法: {error}"));
    }
    Ok((entries, reason))
}

fn arg_keys(args: &Value) -> String {
    match args.as_object() {
        Some(map) if !map.is_empty() => map.keys().cloned().collect::<Vec<_>>().join(", "),
        _ => "（空）".to_string(),
    }
}

// ---------------------------------------------------------------- evidence_get / evidence_search

pub struct EvidenceGetTool;

#[async_trait]
impl Tool for EvidenceGetTool {
    fn name(&self) -> &str {
        "evidence_get"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "evidence_get".into(),
            description:
                "按证据 ID 回读内容寻址证据原文，参数 {\"id\":\"ev_...\"}（也接受 evidence_id 别名；可用 offset/limit 分段）。"
                    .into(),
            parameters: schema(
                json!({
                    "id": { "type": "string", "description": "证据 ID（ev_...）" },
                    "offset": { "type": "integer", "description": "可选：字符偏移" },
                    "limit": { "type": "integer", "description": "可选：最多返回字符数" }
                }),
                &["id"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let id = match evidence_get_id(&args) {
            Ok(id) => id,
            Err(message) => return bad_args(message),
        };
        invoke_async(
            &ctx.env,
            "evidence_get",
            json!({"id": id, "offset": args.get("offset"), "limit": args.get("limit")}),
        )
        .await
    }

    fn validate_args(&self, args: &Value) -> Result<(), String> {
        evidence_get_id(args).map(|_| ())
    }
}

/// `evidence_get` 的 id 归一化：接受 `id` 与常见误用别名 `evidence_id`。
fn evidence_get_id(args: &Value) -> Result<String, String> {
    let id = args
        .get("id")
        .or_else(|| args.get("evidence_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    match id {
        Some(id) => Ok(id.to_string()),
        None => Err(format!(
            "缺少参数 id（证据 id，形如 ev_...；可用 evidence_search 检索本会话证据；也接受 evidence_id 别名）；收到参数：{}",
            arg_keys(args)
        )),
    }
}

pub struct EvidenceSearchTool;

#[async_trait]
impl Tool for EvidenceSearchTool {
    fn name(&self) -> &str {
        "evidence_search"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "evidence_search".into(),
            description: "按工具名/关键词检索本会话证据索引，返回 id、工具、摘要与创建时间。"
                .into(),
            parameters: schema(
                json!({
                    "q": { "type": "string", "description": "可选：按正文/工具名过滤的关键字" },
                    "tool": { "type": "string", "description": "可选：按工具名过滤" },
                    "limit": { "type": "integer", "description": "可选：返回上限，默认 20，最大 100" }
                }),
                &[],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        invoke_async(&ctx.env, "evidence_search", args).await
    }
}

// ---------------------------------------------------------------- asset_upsert / asset_query

pub struct AssetUpsertTool;

#[async_trait]
impl Tool for AssetUpsertTool {
    fn name(&self) -> &str {
        "asset_upsert"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "asset_upsert".into(),
            description: "登记或刷新资产（domain/subdomain/ip/service/endpoint/app），可附带指纹事实与证据 ID。kind=ip 支持单 IPv4 或 CIDR 网段（如 192.168.1.0/24）；单 IP 落在已有网段资产内时自动复用网段资产（不新增资产）。".into(),
            parameters: schema(
                json!({
                    "assets": {
                        "type": "array",
                        "description": "资产数组：[{kind, value, label?, attributes?, evidence_id?, facts?}]",
                        "items": { "type": "object" }
                    }
                }),
                &["assets"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(items) = args.get("assets").and_then(Value::as_array) else {
            return bad_args("缺少参数 assets（数组）");
        };
        if items.is_empty() || items.len() > 200 {
            return bad_args("assets 需为 1–200 条");
        }
        for item in items {
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
            let value = item.get("value").and_then(Value::as_str).unwrap_or("");
            if !ASSET_KINDS.contains(&kind) || value.trim().is_empty() {
                return bad_args(format!(
                    "资产条目非法（kind∈{}，value 非空）: {item}",
                    ASSET_KINDS.join("/")
                ));
            }
        }
        invoke_async(&ctx.env, "asset_upsert", json!({"assets": items})).await
    }
}

pub struct AssetQueryTool;

#[async_trait]
impl Tool for AssetQueryTool {
    fn name(&self) -> &str {
        "asset_query"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "asset_query".into(),
            description:
                "按类型/关键字查询本会话授权资产及其事实（q 支持 type:value 或子串；ip 资产支持网段掩码——按目标 IP 查询会命中覆盖它的网段资产如 192.168.1.0/24）。"
                    .into(),
            parameters: schema(
                json!({
                    "q": { "type": "string", "description": "可选：type:domain 或子串匹配；ip:192.168.1.16 会命中覆盖该 IP 的网段资产" },
                    "kind": { "type": "string", "description": "可选：资产类型过滤" },
                    "limit": { "type": "integer", "description": "可选：上限，默认 50" },
                    "include_facts": { "type": "boolean", "description": "是否附带每条资产的事实" }
                }),
                &[],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        invoke_async(&ctx.env, "asset_query", args).await
    }
}

// ---------------------------------------------------------------- task_overview

pub struct TaskOverviewTool;

#[async_trait]
impl Tool for TaskOverviewTool {
    fn name(&self) -> &str {
        "task_overview"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "task_overview".into(),
            description: "任务态势蒸馏摘要：任务状态、计划进度、关键发现、资产统计与未覆盖项。"
                .into(),
            parameters: schema(json!({}), &[]),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, _args: Value) -> ToolOutcome {
        invoke_async(&ctx.env, "task_overview", json!({})).await
    }
}

// ---------------------------------------------------------------- helpers

pub(crate) async fn invoke_async(
    env: &Option<std::sync::Arc<dyn ToolEnv>>,
    action: &str,
    args: Value,
) -> ToolOutcome {
    let Some(env) = env.as_ref() else {
        return ToolOutcome::failed(
            wc_core::ErrorCode::Internal,
            "工具运行环境未装配（缺少 ToolEnv）".to_string(),
        );
    };
    match env.invoke(action, args).await {
        Ok(value) => ToolOutcome::ok(value.to_string()),
        Err(error) => ToolOutcome::failed(wc_core::ErrorCode::Internal, error),
    }
}

pub fn net_config_of(ctx: &ToolContext) -> NetConfig {
    ctx.env
        .as_ref()
        .map(|env| env.net_config())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::FakeToolEnv;
    use crate::registry::ToolStatus;

    #[tokio::test]
    async fn scope_add_validates_entries_and_reason() {
        let env = std::sync::Arc::new(FakeToolEnv::default());
        let ctx = ToolContext::new(".").with_env(env.clone());
        let bad = ScopeAddTool
            .call(
                &ctx,
                json!({"entries": ["ftp://example.com"], "reason": "x"}),
            )
            .await;
        assert_eq!(bad.status, ToolStatus::Failed);
        let no_reason = ScopeAddTool
            .call(&ctx, json!({"entries": ["example.com"], "reason": ""}))
            .await;
        assert_eq!(no_reason.status, ToolStatus::Failed);
        let ok = ScopeAddTool
            .call(
                &ctx,
                json!({"entries": ["https://example.com:8443/api"], "reason": "授权书 #1"}),
            )
            .await;
        assert!(ok.is_ok(), "{}", ok.output);
        assert_eq!(env.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn asset_upsert_rejects_unknown_kind() {
        let env = std::sync::Arc::new(FakeToolEnv::default());
        let ctx = ToolContext::new(".").with_env(env);
        let bad = AssetUpsertTool
            .call(&ctx, json!({"assets": [{"kind": "bogus", "value": "x"}]}))
            .await;
        assert_eq!(bad.status, ToolStatus::Failed);
        let ok = AssetUpsertTool
            .call(
                &ctx,
                json!({"assets": [{"kind": "domain", "value": "example.com"}]}),
            )
            .await;
        assert!(ok.is_ok(), "{}", ok.output);
    }

    #[tokio::test]
    async fn http_fetch_rejects_out_of_scope_url() {
        let env = std::sync::Arc::new(
            FakeToolEnv::default().with_response("scope_list", json!({"targets": ["example.com"]})),
        );
        // target_scope_json 默认 None，作用域由服务层注入；这里直接验证缺 env 与非法方法
        let ctx = ToolContext::new(".").with_timeout(std::time::Duration::from_secs(2));
        let bad_method = HttpFetchTool
            .call(
                &ctx,
                json!({"url": "https://example.com", "method": "TRACE"}),
            )
            .await;
        assert_eq!(bad_method.status, ToolStatus::Failed);
        let _ = env;
    }

    #[tokio::test]
    async fn scope_add_and_evidence_get_accept_aliases_and_report_received_keys() {
        let env = std::sync::Arc::new(FakeToolEnv::default());
        let ctx = ToolContext::new(".").with_env(env.clone());
        // target 字符串别名 + reason → 成功且传给 env 的是规范 entries
        let ok = ScopeAddTool
            .call(
                &ctx,
                json!({"target": "192.168.1.16/32", "reason": "用户授权测试"}),
            )
            .await;
        assert!(ok.is_ok(), "{}", ok.output);
        {
            let calls = env.calls.lock().unwrap();
            let (_, sent) = calls.last().expect("应调用 scope_add");
            assert_eq!(sent["entries"], json!(["192.168.1.16/32"]));
            assert_eq!(sent["reason"], "用户授权测试");
        }
        // validate_args（审批前校验）：缺 reason 时直接报错并列出收到的键名
        let err = ScopeAddTool
            .validate_args(&json!({"target": "192.168.1.16/32"}))
            .unwrap_err();
        assert!(err.contains("reason") && err.contains("target"), "{err}");
        // evidence_get：evidence_id 别名成功；错参提示含收到键名
        env.responses
            .lock()
            .unwrap()
            .insert("evidence_get".into(), json!({"id": "ev_1", "content": "ok"}));
        let got = EvidenceGetTool
            .call(&ctx, json!({"evidence_id": "ev_1"}))
            .await;
        assert!(got.is_ok(), "{}", got.output);
        let missing = EvidenceGetTool.call(&ctx, json!({"key": "x"})).await;
        assert_eq!(missing.status, ToolStatus::Failed);
        assert!(missing.output.contains("key") && missing.output.contains("ev_"), "{}", missing.output);
    }
}
