//! 通知渠道：webhook / feishu / dingtalk 推送 + 测试 + 投递记录。
//!
//! 触发事件：`run.completed` / `run.failed` / `run.cancelled` / `run.paused` /
//! `run.budget_exhausted` / `subagent.finished` / `approval.pending` / `question.pending`。
//! 渠道可订阅事件（空 = 全部）。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use wc_store::{NewNotifyChannel, NotifyChannelPatch, NotifyChannelRow};
use wc_tools::{ApprovalDecision, ApprovalHandler, ApprovalRequest, ApprovalResolution};

use crate::error::HttpError;
use crate::state::AppState;
use wc_core::ErrorCode;

/// 支持订阅的事件目录。
pub const EVENT_CATALOG: [&str; 8] = [
    "run.completed",
    "run.failed",
    "run.cancelled",
    "run.paused",
    "run.budget_exhausted",
    "subagent.finished",
    "approval.pending",
    "question.pending",
];

const KINDS: [&str; 3] = ["webhook", "feishu", "dingtalk"];

fn bad_request(message: impl Into<String>) -> HttpError {
    HttpError::new(ErrorCode::Validation, message)
}

/// 读取一个生效设置（默认值走 setting spec）。
pub(crate) async fn effective_setting(state: &AppState, key: &str) -> Value {
    match state.store.settings_snapshot().await {
        Ok(snapshot) => snapshot
            .into_iter()
            .find(|(name, _, _)| name == key)
            .map(|(_, value, _)| value)
            .unwrap_or(Value::Null),
        Err(_) => Value::Null,
    }
}

/// 异步派发一个事件（不阻塞调用方）。
pub fn dispatch_async(state: &Arc<AppState>, event: &str, payload: Value) {
    let state = state.clone();
    let event = event.to_string();
    tokio::spawn(async move {
        dispatch(&state, &event, payload).await;
    });
}

/// 派发事件到所有启用且订阅了该事件的渠道，并记录投递结果。
pub async fn dispatch(state: &Arc<AppState>, event: &str, payload: Value) {
    let enabled = wc_core::settings::bool_or(
        Some(&effective_setting(state, "notify.enabled").await),
        "notify.enabled",
    );
    if !enabled {
        return;
    }
    let channels = match state.store.list_notify_channels().await {
        Ok(channels) => channels,
        Err(error) => {
            tracing::warn!(%error, "读取通知渠道失败");
            return;
        }
    };
    let timeout_seconds = wc_core::settings::int_or(
        Some(&effective_setting(state, "notify.timeout_seconds").await),
        "notify.timeout_seconds",
    )
    .clamp(1, 60) as u64;
    for channel in channels {
        if !channel.enabled || !channel_subscribes(&channel, event) {
            continue;
        }
        let secret = match decrypt_secret(state, channel.secret.as_deref()) {
            Ok(secret) => secret,
            Err(error) => {
                tracing::warn!(channel = %channel.id, "通知渠道密钥解密失败：{}", error.inner().message);
                None
            }
        };
        let result =
            send_channel(&channel, secret.as_deref(), event, &payload, timeout_seconds).await;
        let record = state
            .store
            .insert_notify_delivery(
                Some(channel.id.clone()),
                Some(channel.name.clone()),
                event.to_string(),
                result.ok,
                result.status_code,
                result.error.clone(),
            )
            .await;
        if let Err(error) = record {
            tracing::warn!(%error, "写通知投递记录失败");
        }
    }
    let _ = state.store.prune_notify_deliveries(1000).await;
}

fn channel_subscribes(channel: &NotifyChannelRow, event: &str) -> bool {
    let events: Vec<String> = serde_json::from_str(&channel.events).unwrap_or_default();
    events.is_empty() || events.iter().any(|item| item == event)
}

struct SendResult {
    ok: bool,
    status_code: Option<i64>,
    error: Option<String>,
}

fn event_title(event: &str) -> &'static str {
    match event {
        "run.completed" => "运行完成",
        "run.failed" => "运行失败",
        "run.cancelled" => "运行已取消",
        "run.paused" => "运行已暂停",
        "run.budget_exhausted" => "运行预算耗尽",
        "subagent.finished" => "子代理结束",
        "approval.pending" => "待审批",
        "question.pending" => "待回答",
        "test" => "测试通知",
        _ => "wind-chalk 通知",
    }
}

fn event_text(event: &str, payload: &Value) -> String {
    if let Some(text) = payload.get("text").and_then(Value::as_str) {
        return text.to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(session_id) = payload.get("session_id").and_then(Value::as_str) {
        parts.push(format!("会话: {session_id}"));
    }
    if let Some(run_id) = payload.get("run_id").and_then(Value::as_str) {
        parts.push(format!("运行: {run_id}"));
    }
    if let Some(subagent_id) = payload.get("subagent_id").and_then(Value::as_str) {
        parts.push(format!("子代理: {subagent_id}"));
    }
    if let Some(tool) = payload.get("tool_name").and_then(Value::as_str) {
        parts.push(format!("工具: {tool}"));
    }
    if let Some(status) = payload.get("status").and_then(Value::as_str) {
        parts.push(format!("状态: {status}"));
    }
    if let Some(error) = payload.get("error").and_then(Value::as_str) {
        parts.push(format!("错误: {error}"));
    }
    if parts.is_empty() {
        event.to_string()
    } else {
        format!("{}（{}）", event_title(event), parts.join("，"))
    }
}

/// 加密通知密钥（API 输入 → DB 存储格式 `enc:<hex>`）。
fn encrypt_secret(state: &AppState, plain: Option<&str>) -> Result<Option<String>, HttpError> {
    let Some(secret) = plain.map(str::trim).filter(|secret| !secret.is_empty()) else {
        return Ok(None);
    };
    let blob = state
        .secrets
        .encrypt(secret)
        .map_err(HttpError::from)?;
    Ok(Some(format!("enc:{}", hex::encode(blob))))
}

/// 解密 DB 里存储的通知密钥。
fn decrypt_secret(state: &AppState, stored: Option<&str>) -> Result<Option<String>, HttpError> {
    let Some(stored) = stored.map(str::trim).filter(|stored| !stored.is_empty()) else {
        return Ok(None);
    };
    let Some(hex_blob) = stored.strip_prefix("enc:") else {
        return Err(HttpError::new(
            ErrorCode::Validation,
            "通知渠道密钥格式无效，请重新填写保存",
        ));
    };
    let blob = hex::decode(hex_blob)
        .map_err(|_| HttpError::new(ErrorCode::Validation, "通知渠道密钥格式无效，请重新填写保存"))?;
    let plain = state
        .secrets
        .decrypt(&blob)
        .map_err(HttpError::from)?;
    Ok(Some(plain))
}

/// 手写 HMAC-SHA256（RFC 2104），避免额外引入 hmac crate。
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    const BLOCK: usize = 64;
    let mut normalized = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        normalized[..32].copy_from_slice(&digest);
    } else {
        normalized[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36u8; BLOCK];
    let mut outer_pad = [0x5cu8; BLOCK];
    for index in 0..BLOCK {
        inner_pad[index] ^= normalized[index];
        outer_pad[index] ^= normalized[index];
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(data);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_digest);
    let out = outer.finalize();
    let mut result = [0u8; 32];
    result.copy_from_slice(&out);
    result
}

/// 解析 URL 的 scheme 与 host/port（仅支持标准 http/https 形式）。
fn parse_url_target(url: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    if let Some(stripped) = authority.strip_prefix('[') {
        let (host, tail) = stripped.split_once(']')?;
        let port = tail
            .strip_prefix(':')
            .and_then(|port| port.parse::<u16>().ok())
            .unwrap_or(default_port);
        Some((scheme, host.to_ascii_lowercase(), port))
    } else {
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (
                host.to_string(),
                port.parse::<u16>().unwrap_or(default_port),
            ),
            None => (authority.to_string(), default_port),
        };
        if host.is_empty() {
            return None;
        }
        Some((scheme, host.to_ascii_lowercase(), port))
    }
}

fn is_private_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || octets[0] == 0
                || (octets[0] == 100 && (64..128).contains(&octets[1]))
                || (octets[0] == 169 && octets[1] == 254)
        }
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_multicast()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| is_private_ip(std::net::IpAddr::V4(mapped)))
        }
    }
}

/// 校验通知目标 URL：仅 http/https，默认拦截私网/环回/链路本地目标（解析后 IP 也检查）。
async fn check_url_target(url: &str, allow_private: bool) -> Result<(), HttpError> {
    let Some((_scheme, host, port)) = parse_url_target(url) else {
        return Err(bad_request("通知 URL 必须以 http:// 或 https:// 开头且格式合法"));
    };
    if allow_private {
        return Ok(());
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if is_private_ip(ip) {
            return Err(bad_request(
                "通知 URL 指向私网/环回地址；如确需本地推送请开启设置 notify.allow_private_urls",
            ));
        }
        return Ok(());
    }
    let resolved = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|_| bad_request(format!("通知 URL 域名无法解析：{host}")))?;
    let mut any = false;
    for addr in resolved {
        any = true;
        if is_private_ip(addr.ip()) {
            return Err(bad_request(
                "通知 URL 解析到私网/环回地址；如确需本地推送请开启设置 notify.allow_private_urls",
            ));
        }
    }
    if !any {
        return Err(bad_request(format!("通知 URL 域名无法解析：{host}")));
    }
    Ok(())
}

async fn allow_private_urls(state: &AppState) -> bool {
    wc_core::settings::bool_or(
        Some(&effective_setting(state, "notify.allow_private_urls").await),
        "notify.allow_private_urls",
    )
}

async fn send_channel(
    channel: &NotifyChannelRow,
    secret: Option<&str>,
    event: &str,
    payload: &Value,
    timeout_seconds: u64,
) -> SendResult {
    let title = wc_core::redact::scrub_secrets(
        payload
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_else(|| event_title(event)),
    );
    let text = wc_core::redact::scrub_secrets(&event_text(event, payload));
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_seconds))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            return SendResult {
                ok: false,
                status_code: None,
                error: Some(format!("创建 HTTP 客户端失败: {error}")),
            };
        }
    };
    let request = match channel.kind.as_str() {
        "webhook" => {
            let body = match serde_json::to_string(&json!({
                "event": event,
                "title": title,
                "text": text,
                "ts": wc_core::clock::now_ms(),
                "data": payload,
            })) {
                Ok(body) => body,
                Err(error) => {
                    return SendResult {
                        ok: false,
                        status_code: None,
                        error: Some(format!("序列化通知内容失败: {error}")),
                    };
                }
            };
            let mut request = client
                .post(&channel.url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.clone());
            if let Some(secret) = secret.filter(|secret| !secret.is_empty()) {
                let signature = hmac_sha256(secret.as_bytes(), body.as_bytes());
                request = request.header("x-wc-signature", format!("sha256={}", hex::encode(signature)));
            }
            request
        }
        "feishu" => client.post(&channel.url).json(&json!({
            "msg_type": "text",
            "content": { "text": format!("{title}\n{text}") },
        })),
        "dingtalk" => client.post(&channel.url).json(&json!({
            "msgtype": "text",
            "text": { "content": format!("{title}\n{text}") },
        })),
        other => {
            return SendResult {
                ok: false,
                status_code: None,
                error: Some(format!("未知通知渠道类型：{other}")),
            };
        }
    };
    match request.send().await {
        Ok(response) => {
            let status = response.status();
            let status_code = Some(status.as_u16() as i64);
            let body = response.text().await.unwrap_or_default();
            if !status.is_success() {
                return SendResult {
                    ok: false,
                    status_code,
                    error: Some(format!(
                        "HTTP {}: {}",
                        status.as_u16(),
                        body.chars().take(300).collect::<String>()
                    )),
                };
            }
            // 飞书/钉钉可能 HTTP 200 但业务码非 0（通用 webhook 不检查业务码）
            if matches!(channel.kind.as_str(), "feishu" | "dingtalk")
                && let Ok(parsed) = serde_json::from_str::<Value>(&body)
            {
                let code = parsed
                    .get("code")
                    .or_else(|| parsed.get("errcode"))
                    .and_then(Value::as_i64);
                if let Some(code) = code
                    && code != 0
                {
                    let message = parsed
                        .get("msg")
                        .or_else(|| parsed.get("errmsg"))
                        .and_then(Value::as_str)
                        .unwrap_or("未知错误");
                    return SendResult {
                        ok: false,
                        status_code,
                        error: Some(format!("平台返回 code={code}: {message}")),
                    };
                }
            }
            SendResult {
                ok: true,
                status_code,
                error: None,
            }
        }
        Err(error) => SendResult {
            ok: false,
            status_code: None,
            error: Some(error.to_string()),
        },
    }
}

// ---------------------------------------------------------------- API

fn channel_to_json(channel: &NotifyChannelRow) -> Value {
    let events: Value = serde_json::from_str(&channel.events).unwrap_or_else(|_| json!([]));
    json!({
        "id": channel.id,
        "name": channel.name,
        "kind": channel.kind,
        "url": channel.url,
        "has_secret": channel.secret.as_deref().is_some_and(|value| !value.is_empty()),
        "events": events,
        "enabled": channel.enabled,
        "created_at": channel.created_at,
        "updated_at": channel.updated_at,
    })
}

fn validate_channel_fields(name: &str, kind: &str, events: &[String]) -> Result<(), HttpError> {
    if name.trim().is_empty() {
        return Err(bad_request("通知渠道名称不能为空"));
    }
    if name.chars().count() > 80 {
        return Err(bad_request("通知渠道名称过长（最多 80 字）"));
    }
    if !KINDS.contains(&kind) {
        return Err(bad_request(format!(
            "不支持的通知渠道类型：{kind}（允许 {}）",
            KINDS.join("/")
        )));
    }
    for event in events {
        if !EVENT_CATALOG.contains(&event.as_str()) {
            return Err(bad_request(format!(
                "未知通知事件：{event}（允许 {}）",
                EVENT_CATALOG.join("/")
            )));
        }
    }
    Ok(())
}

fn events_to_json(events: &[String]) -> String {
    let mut deduped: Vec<String> = Vec::new();
    for event in events {
        if !deduped.contains(event) {
            deduped.push(event.clone());
        }
    }
    serde_json::to_string(&deduped).unwrap_or_else(|_| "[]".to_string())
}

/// `GET /api/notify/channels`：渠道列表 + 事件目录。
pub async fn list_notify_channels(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, HttpError> {
    let channels = state
        .store
        .list_notify_channels()
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({
        "channels": channels.iter().map(channel_to_json).collect::<Vec<_>>(),
        "events": EVENT_CATALOG,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SaveNotifyChannelBody {
    pub name: String,
    pub kind: String,
    pub url: String,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// `POST /api/notify/channels`：新建渠道。
pub async fn create_notify_channel(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SaveNotifyChannelBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let kind = body.kind.trim().to_ascii_lowercase();
    let url = body.url.trim().to_string();
    validate_channel_fields(&body.name, &kind, &body.events)?;
    check_url_target(&url, allow_private_urls(&state).await).await?;
    let secret = encrypt_secret(&state, body.secret.as_deref())?;
    let channel = state
        .store
        .create_notify_channel(NewNotifyChannel {
            name: body.name.trim().to_string(),
            kind,
            url,
            secret,
            events: events_to_json(&body.events),
            enabled: body.enabled.unwrap_or(true),
        })
        .await
        .map_err(HttpError::from)?;
    Ok((StatusCode::CREATED, Json(channel_to_json(&channel))))
}

#[derive(Debug, Deserialize)]
pub struct PatchNotifyChannelBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub events: Option<Vec<String>>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// `PATCH /api/notify/channels/{id}`：更新渠道。
pub async fn update_notify_channel(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<PatchNotifyChannelBody>,
) -> Result<Json<Value>, HttpError> {
    let Some(existing) = state
        .store
        .get_notify_channel(&id)
        .await
        .map_err(HttpError::from)?
    else {
        return Err(HttpError::new(ErrorCode::NotFound, "通知渠道不存在"));
    };
    let name = body.name.unwrap_or(existing.name.clone());
    let kind = body
        .kind
        .map(|kind| kind.trim().to_ascii_lowercase())
        .unwrap_or(existing.kind.clone());
    let url = body
        .url
        .map(|url| url.trim().to_string())
        .unwrap_or(existing.url.clone());
    let events_owned = body
        .events
        .clone()
        .unwrap_or_else(|| serde_json::from_str(&existing.events).unwrap_or_default());
    validate_channel_fields(&name, &kind, &events_owned)?;
    check_url_target(&url, allow_private_urls(&state).await).await?;
    let secret = match body.secret.as_deref() {
        // 显式传空串 = 清除密钥
        Some(text) if text.trim().is_empty() => Some(String::new()),
        Some(text) => encrypt_secret(&state, Some(text))?.or(Some(String::new())),
        None => None,
    };
    let patch = NotifyChannelPatch {
        name: Some(name.trim().to_string()),
        kind: Some(kind),
        url: Some(url),
        secret,
        events: body.events.map(|events| events_to_json(&events)),
        enabled: body.enabled,
    };
    let channel = state
        .store
        .update_notify_channel(&id, patch)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "通知渠道不存在"))?;
    Ok(Json(channel_to_json(&channel)))
}

/// `DELETE /api/notify/channels/{id}`：删除渠道。
pub async fn delete_notify_channel(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let deleted = state
        .store
        .delete_notify_channel(&id)
        .await
        .map_err(HttpError::from)?;
    if !deleted {
        return Err(HttpError::new(ErrorCode::NotFound, "通知渠道不存在"));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// `POST /api/notify/channels/{id}/test`：发一条测试通知。
pub async fn test_notify_channel(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let Some(channel) = state
        .store
        .get_notify_channel(&id)
        .await
        .map_err(HttpError::from)?
    else {
        return Err(HttpError::new(ErrorCode::NotFound, "通知渠道不存在"));
    };
    let timeout_seconds = wc_core::settings::int_or(
        Some(&effective_setting(&state, "notify.timeout_seconds").await),
        "notify.timeout_seconds",
    )
    .clamp(1, 60) as u64;
    let payload = json!({
        "title": "测试通知",
        "text": "这是一条来自 wind-chalk 的测试通知，看到它说明渠道配置可用。",
    });
    let secret = decrypt_secret(&state, channel.secret.as_deref())?;
    let result = send_channel(&channel, secret.as_deref(), "test", &payload, timeout_seconds).await;
    let _ = state
        .store
        .insert_notify_delivery(
            Some(channel.id.clone()),
            Some(channel.name.clone()),
            "test".to_string(),
            result.ok,
            result.status_code,
            result.error.clone(),
        )
        .await;
    let _ = state.store.prune_notify_deliveries(1000).await;
    Ok(Json(json!({
        "ok": result.ok,
        "status_code": result.status_code,
        "error": result.error,
    })))
}

/// `GET /api/notify/deliveries`：最近投递记录。
pub async fn list_notify_deliveries(
    State(state): State<Arc<AppState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(30);
    let deliveries = state
        .store
        .list_notify_deliveries(limit)
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({ "deliveries": deliveries })))
}

// ---------------------------------------------------------------- 审批/问答通知包装

/// 审批前先推一条待审批通知，再转给真正的审批登记表。
pub struct NotifyingApprovalHandler {
    inner: Arc<crate::approvals::ApprovalRegistry>,
    state: Arc<AppState>,
    /// 本轮运行的多角色运行时（approver 角色自动审批用）。
    runtime: Arc<wc_llm::ModelRuntime>,
    /// 本轮生效设置快照（审批自动开关 / 风险上限 / 超时）。
    settings: std::collections::HashMap<String, Value>,
    session_id: String,
    run_id: String,
}

impl NotifyingApprovalHandler {
    pub fn new(
        inner: Arc<crate::approvals::ApprovalRegistry>,
        state: Arc<AppState>,
        runtime: Arc<wc_llm::ModelRuntime>,
        settings: std::collections::HashMap<String, Value>,
        session_id: String,
        run_id: String,
    ) -> Self {
        Self {
            inner,
            state,
            runtime,
            settings,
            session_id,
            run_id,
        }
    }
}

#[async_trait]
impl ApprovalHandler for NotifyingApprovalHandler {
    async fn decide_resolved(&self, request: ApprovalRequest) -> ApprovalResolution {
        // 模型自动审批：仅在开关开启、风险档不超上限且置信度达标时自动 allow_once；否则回落人工。
        if let Some(resolution) =
            crate::approver::review_tool_call(&self.runtime, &request, &self.settings).await
        {
            return resolution;
        }
        ApprovalResolution::human(self.decide(request).await)
    }

    async fn decide(&self, request: ApprovalRequest) -> ApprovalDecision {
        dispatch_async(
            &self.state,
            "approval.pending",
            json!({
                "session_id": self.session_id,
                "run_id": self.run_id,
                "approval_id": request.approval_id,
                "tool_name": request.tool_name,
                "risk": request.risk.as_str(),
                "title": "需要审批",
                "text": format!(
                    "工具 {} 请求审批（风险 {}），会话 {}",
                    request.tool_name,
                    request.risk.as_str(),
                    self.session_id
                ),
            }),
        );
        self.inner.decide(request).await
    }
}

/// 提问前先推一条待回答通知，再转给真正的问答登记表。
pub struct NotifyingQuestionHandler {
    inner: Arc<crate::questions::QuestionRegistry>,
    state: Arc<AppState>,
    session_id: String,
    run_id: String,
}

impl NotifyingQuestionHandler {
    pub fn new(
        inner: Arc<crate::questions::QuestionRegistry>,
        state: Arc<AppState>,
        session_id: String,
        run_id: String,
    ) -> Self {
        Self {
            inner,
            state,
            session_id,
            run_id,
        }
    }
}

#[async_trait]
impl wc_agent::QuestionHandler for NotifyingQuestionHandler {
    async fn ask(&self, request: wc_agent::QuestionRequest) -> Option<String> {
        let question = request
            .prompt
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("模型有问题需要你回答")
            .to_string();
        dispatch_async(
            &self.state,
            "question.pending",
            json!({
                "session_id": self.session_id,
                "run_id": self.run_id,
                "question_id": request.question_id,
                "title": "需要回答",
                "text": format!("会话 {}：{}", self.session_id, question),
            }),
        );
        self.inner.ask(request).await
    }
}
