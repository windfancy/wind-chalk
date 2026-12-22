//! 健康检查、版本、SSE 投影与静态资源（M1：SSE 增加瞬时增量帧）。

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::{Component, Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{OriginalUri, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use wc_agent::DeltaEvent;
use wc_channel::ChannelStore;
use wc_core::{ApiError, ChannelFilter, ChannelMessage, ErrorCode};

use crate::error::HttpError;
use crate::state::AppState;

/// 没有 `Last-Event-ID` / `after` 时默认回看的通道帧数（§7.3）。
const TAIL_REPLAY: i64 = 500;
/// 每批回放读多少条。
const REPLAY_BATCH: usize = 500;
/// SSE 心跳间隔（秒）。
const HEARTBEAT_SECONDS: u64 = 15;

/// SSE 帧：持久帧（带 `id = seq`）与瞬时增量帧（不带 `id`）。
enum SseFrame {
    Channel(ChannelMessage),
    Delta(DeltaEvent),
}

/// `GET /api/health`：健康检查 + 诊断详情（G8）。
pub async fn health(State(state): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    let schema_version = state.schema_version().await;
    let key_present = state.paths.secret_key.exists();
    let home_writable = state.paths.home_writable();
    // 0.2.0：配置体检（坏规则/非法范围/悬空绑定/关键角色缺失）
    let settings = crate::api::settings_map(&state).await.unwrap_or_default();
    let profiles = state.store.list_profiles().await.unwrap_or_default();
    let bindings = state.store.list_role_bindings().await.unwrap_or_default();
    let active = state.store.active_profile_name().await.ok().flatten();
    let config_issues =
        crate::config_check::config_issues(&settings, &profiles, &bindings, active.as_deref());
    Ok(Json(json!({
        "status": "ok",
        "version": state.version,
        "started_at_ms": state.started_at_ms,
        "uptime_seconds": state.uptime_seconds(),
        "paths": {
            "home": state.paths.home.to_string_lossy(),
            "db_file": state.paths.db_file.to_string_lossy(),
            "web_dir": state.paths.web_dir.to_string_lossy(),
            "evidence_dir": state.paths.evidence_dir.to_string_lossy(),
            "files_dir": state.paths.files_dir.to_string_lossy(),
            "exports_dir": state.paths.exports_dir.to_string_lossy(),
            "logs_dir": state.paths.logs_dir.to_string_lossy(),
        },
        "server": {
            "bind": state.server.bind_addr,
            "host": state.server.host,
            "port": state.server.port,
            "loopback": state.bound_to_loopback(),
            "auth_mode": state.auth_mode.as_str(),
            "port_source": state.server.port_source.as_str(),
            "host_source": state.server.host_source.as_str(),
        },
        "db": {
            "schema_version": schema_version,
            "expected_schema_version": wc_store::migrations::LATEST_VERSION,
            "ok": schema_version == Some(wc_store::migrations::LATEST_VERSION),
        },
        "key": { "present": key_present },
        "home": { "path": state.paths.home.display().to_string(), "writable": home_writable },
        "channel": { "subscribers": state.bus.subscriber_count(), "delta_subscribers": state.deltas.subscriber_count() },
        "runs": { "active": state.runs.active_count() },
        "config_issues": config_issues,
    })))
}

/// `GET /api/version`：版本与兼容性信息。
pub async fn version(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "name": "wind-chalk",
        "version": state.version,
        "schema_version": wc_store::migrations::LATEST_VERSION,
        "api": "v1",
    }))
}

/// `GET /api/sessions/{id}/events`：共享通道 + 流式增量的 SSE 投影（§7.3）。
pub async fn session_events(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>>, HttpError> {
    if !state
        .store
        .session_exists(&session_id)
        .await
        .map_err(HttpError::from)?
    {
        return Err(HttpError::new(
            ErrorCode::NotFound,
            format!("会话不存在: {session_id}"),
        ));
    }

    let after = resolve_after(&state, &session_id, &query, &headers).await?;
    let (tx, rx) = mpsc::channel::<SseFrame>(256);
    tokio::spawn(pump(state.clone(), session_id, after, tx));

    let stream = ReceiverStream::new(rx).map(|frame| Ok::<Event, Infallible>(to_event(&frame)));
    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(HEARTBEAT_SECONDS))
            .text("ping"),
    ))
}

/// `Last-Event-ID`（优先）> `?after=` > 尾部回看。
async fn resolve_after(
    state: &AppState,
    session_id: &str,
    query: &HashMap<String, String>,
    headers: &HeaderMap,
) -> Result<i64, HttpError> {
    let from_header = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let explicit = from_header.or_else(|| {
        query
            .get("after")
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    });

    match explicit {
        Some(text) => text.parse::<i64>().map_err(|_| {
            HttpError(
                ApiError::new(
                    ErrorCode::Validation,
                    format!("after/Last-Event-ID 不是合法的 seq: {text}"),
                )
                .with_field("after"),
            )
        }),
        None => {
            let head = state.store.session_next_seq(session_id).await.unwrap_or(0);
            Ok((head - TAIL_REPLAY).max(0))
        }
    }
}

/// 后台任务：先按 seq 回放持久帧，再转发通道广播与瞬时增量。
async fn pump(state: Arc<AppState>, session_id: String, after: i64, tx: mpsc::Sender<SseFrame>) {
    let mut last = after;
    let mut channel_rx = state.bus.subscribe();
    let mut delta_rx = state.deltas.subscribe();

    if !replay(&state, &session_id, &mut last, &tx).await {
        return;
    }

    loop {
        tokio::select! {
            received = channel_rx.recv() => match received {
                Ok(message) => {
                    if message.session_id != session_id || message.seq <= last {
                        continue;
                    }
                    last = message.seq;
                    if tx.send(SseFrame::Channel(message)).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::debug!(skipped, session = %session_id, "SSE 订阅落后，回库重放");
                    if !replay(&state, &session_id, &mut last, &tx).await {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
            received = delta_rx.recv() => match received {
                Ok(event) => {
                    if event.session_id != session_id {
                        continue;
                    }
                    if tx.send(SseFrame::Delta(event)).await.is_err() {
                        return;
                    }
                }
                // 增量可丢：刷新后前端以 messages 表为准（§7.3）。
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            },
        }
    }
}

/// 从库里按 `last` 之后补放；返回 `false` 表示客户端已断开或读库失败。
async fn replay(
    state: &AppState,
    session_id: &str,
    last: &mut i64,
    tx: &mpsc::Sender<SseFrame>,
) -> bool {
    loop {
        let batch = match state
            .store
            .read_after(session_id, *last, &ChannelFilter::default(), REPLAY_BATCH)
            .await
        {
            Ok(batch) => batch,
            Err(error) => {
                tracing::warn!(%error, session = %session_id, "SSE 回放读库失败");
                return false;
            }
        };
        let count = batch.len();
        for message in batch {
            *last = message.seq;
            if tx.send(SseFrame::Channel(message)).await.is_err() {
                return false;
            }
        }
        if count < REPLAY_BATCH {
            return true;
        }
    }
}

/// 帧编码：持久帧带 `id = seq`，瞬时增量帧**不带 id**（不污染 `Last-Event-ID`）。
fn to_event(frame: &SseFrame) -> Event {
    match frame {
        SseFrame::Channel(message) => {
            let data = serde_json::to_string(message).unwrap_or_else(|_| "{}".to_string());
            Event::default()
                .id(message.seq.to_string())
                .event(message.event_name())
                .data(data)
        }
        SseFrame::Delta(event) => {
            let data = serde_json::to_string(event).unwrap_or_else(|_| "{}".to_string());
            Event::default().event("execution.delta").data(data)
        }
    }
}

/// 未匹配路由：`/api/*` 返回 JSON 404，其余交给静态资源处理器。
pub async fn static_or_404(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let path = uri.path();
    if path.starts_with("/api/") || path == "/api" {
        return HttpError::new(ErrorCode::NotFound, format!("未知接口: {path}")).into_response();
    }
    serve_static(&state, path).await
}

async fn serve_static(state: &AppState, uri_path: &str) -> Response {
    let relative = if uri_path == "/" || uri_path.is_empty() {
        "index.html"
    } else {
        uri_path.trim_start_matches('/')
    };
    let Some(target) = safe_join(&state.web_dir, relative) else {
        return not_found_page("非法路径");
    };
    // 1) 磁盘上的 --web-dir（开发时改完刷新即生效）
    if let Ok(bytes) = tokio::fs::read(&target).await {
        let mime = mime_guess::from_path(&target).first_or_octet_stream();
        return static_response(bytes, mime.as_ref(), "no-cache");
    }
    // 2) 编译期内嵌的 web/（单文件发布用，M7）
    if let Some((bytes, mime)) = crate::assets::get(relative) {
        return static_response(bytes, &mime, "no-cache");
    }
    not_found_page("未找到文件")
}

fn static_response(bytes: Vec<u8>, mime: &str, cache: &'static str) -> Response {
    let mut response = (StatusCode::OK, bytes).into_response();
    if let Ok(value) = header::HeaderValue::from_str(mime) {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static(cache),
    );
    response
}

fn not_found_page(reason: &str) -> Response {
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>404 · wind-chalk</title>\
         <link rel=\"stylesheet\" href=\"/css/app.css\">\
         <body class=\"not-found\"><h1>404</h1><p>{reason}</p>\
         <p><a href=\"/\">回到工作台</a></p></body>"
    );
    (StatusCode::NOT_FOUND, axum::response::Html(html)).into_response()
}

/// 把 URL 路径安全地拼到静态根下（拒绝 `..`、绝对路径、反斜杠、空段逃逸）。
pub fn safe_join(root: &FsPath, relative: &str) -> Option<PathBuf> {
    if relative.is_empty() || relative.contains('\0') || relative.contains('\\') {
        return None;
    }
    let mut joined = root.to_path_buf();
    for component in FsPath::new(relative).components() {
        match component {
            Component::Normal(part) => joined.push(part),
            Component::CurDir => continue,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if joined.starts_with(root) {
        Some(joined)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_join_accepts_plain_relative_paths() {
        let root = PathBuf::from("/srv/web");
        assert_eq!(
            safe_join(&root, "js/main.js"),
            Some(PathBuf::from("/srv/web/js/main.js"))
        );
        assert_eq!(
            safe_join(&root, "index.html"),
            Some(PathBuf::from("/srv/web/index.html"))
        );
    }

    #[test]
    fn safe_join_rejects_traversal_and_absolute_paths() {
        let root = PathBuf::from("/srv/web");
        assert!(safe_join(&root, "../secrets.txt").is_none());
        assert!(safe_join(&root, "js/../../etc/passwd").is_none());
        assert!(safe_join(&root, "/etc/passwd").is_none());
        assert!(safe_join(&root, "..\\windows").is_none());
        assert!(safe_join(&root, "").is_none());
    }

    #[test]
    fn persisted_frames_carry_seq_as_event_id() {
        let message = ChannelMessage {
            seq: 42,
            session_id: "s_1".into(),
            run_id: None,
            channel: wc_core::Channel::Execution,
            kind: "tool.result".into(),
            actor: "execution_manager".into(),
            task_id: None,
            corr_id: None,
            ts: 1,
            payload: json!({"tool_call_id": "call_1"}),
        };
        let debug = format!("{:?}", to_event(&SseFrame::Channel(message)));
        assert!(debug.contains("42"), "{debug}");
        assert!(debug.contains("execution.tool.result"), "{debug}");
        assert!(debug.contains("call_1"), "{debug}");
        assert!(debug.contains("id"), "持久帧必须带 id: {debug}");
    }

    #[test]
    fn delta_frames_have_no_event_id() {
        let event = DeltaEvent::new("s_1", "r_1", 0, wc_agent::DeltaKind::Text, "hi");
        let rendered = format!("{:?}", to_event(&SseFrame::Delta(event)));
        assert!(rendered.contains("execution.delta"), "{rendered}");
        assert!(
            !rendered.contains("event_id: Some") && !rendered.contains("id:"),
            "增量帧不得带 id（会污染 Last-Event-ID）: {rendered}"
        );
    }
}
