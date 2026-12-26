//! HTTP 层集成测试（M0 + M1）：health / version / Host 守卫 / 静态资源 / SSE /
//! 来源守卫（Origin+CSRF）/ 会话 CRUD / 模型 Profile / 端到端运行。

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use wc_agent::DeltaBus;
use wc_channel::{ChannelBus, ChannelWriter};
use wc_core::config::{AuthMode, ResolvedServer, Source};
use wc_core::{Channel, NewChannelMessage};
use wc_server::state::derive_csrf_token_from_key;
use wc_server::{AppState, router};
use wc_store::{Db, Paths, SecretBox, SqliteStore, migrations};

struct Harness {
    app: Router,
    state: Arc<AppState>,
    _dir: tempfile::TempDir,
}

fn harness() -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let web = dir.path().join("web");
    std::fs::create_dir_all(web.join("js")).unwrap();
    std::fs::write(web.join("index.html"), "<!doctype html><title>wc</title>ok").unwrap();
    std::fs::write(web.join("js").join("main.js"), "export const x = 1;\n").unwrap();

    let paths = Paths::resolve(Some(dir.path()), Some(&web), &|_| None).unwrap();
    paths.ensure().unwrap();

    let db = Db::open(&paths.db_file).unwrap();
    db.run_sync(migrations::apply).unwrap();
    let store = Arc::new(SqliteStore::new(db));
    let bus = ChannelBus::new(64);
    let writer = ChannelWriter::spawn(store.clone(), bus.clone());

    let server = ResolvedServer {
        host: "127.0.0.1".into(),
        port: 8888,
        bind_addr: "127.0.0.1:8888".into(),
        allowed_hosts: vec![],
        auth_mode: AuthMode::Auto,
        port_source: Source::Default,
        host_source: Source::Default,
    };
    let state = Arc::new(AppState::new(
        server,
        paths,
        store,
        writer,
        bus,
        DeltaBus::new(64),
        SecretBox::new(&[7u8; 32]),
        derive_csrf_token_from_key(&[7u8; 32]),
    ));
    let app = router(state.clone());
    Harness {
        app,
        state,
        _dir: dir,
    }
}

/// 纯 executor 行为测试关闭 planner：planner 失败现在会直接终止 run（不再降级无计划运行），
/// 固定文本 mock 返回的不是合法计划 JSON，不能作为 executor 用例的前置。
async fn disable_planning(harness: &Harness) {
    let response = harness
        .app
        .clone()
        .oneshot(put_json(
            harness,
            "/api/settings",
            json!({ "patch": { "planning.enabled": false } }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{}", body_text(response).await);
}

async fn body_text(response: axum::response::Response) -> String {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    String::from_utf8_lossy(&bytes).to_string()
}

async fn body_json(response: axum::response::Response) -> serde_json::Value {
    serde_json::from_str(&body_text(response).await).expect("body is JSON")
}

fn get(path: &str) -> Request<Body> {
    Request::builder()
        .uri(path)
        .header(header::HOST, "127.0.0.1:8888")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn health_reports_db_key_and_server_facts() {
    let harness = harness();
    let response = harness
        .app
        .clone()
        .oneshot(get("/api/health"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key("x-request-id"));

    let json = body_json(response).await;
    assert_eq!(json["status"], "ok");
    assert_eq!(json["db"]["ok"], true);
    assert_eq!(
        json["db"]["schema_version"],
        migrations::LATEST_VERSION,
        "全新库迁移后版本应为最新"
    );
    assert_eq!(json["server"]["loopback"], true);
    assert_eq!(json["server"]["auth_mode"], "auto");
    assert_eq!(
        json["key"]["present"], false,
        "M0 未生成密钥，health 只报存在性"
    );
    assert_eq!(json["home"]["writable"], true);
}

#[tokio::test]
async fn version_reports_name_and_schema_version() {
    let harness = harness();
    let response = harness
        .app
        .clone()
        .oneshot(get("/api/version"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["name"], "wind-chalk");
    assert_eq!(json["schema_version"], migrations::LATEST_VERSION);
    assert!(json["version"].as_str().is_some_and(|v| !v.is_empty()));
}

#[tokio::test]
async fn unknown_api_route_returns_json_404_envelope() {
    let harness = harness();
    let response = harness.app.clone().oneshot(get("/api/nope")).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let json = body_json(response).await;
    assert_eq!(json["error"]["code"], "E_NOT_FOUND");
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("/api/nope")
    );
}

#[tokio::test]
async fn security_headers_are_applied_to_every_response() {
    let harness = harness();
    let response = harness
        .app
        .clone()
        .oneshot(get("/api/version"))
        .await
        .unwrap();
    let headers = response.headers();
    assert_eq!(
        headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(headers.get(header::X_FRAME_OPTIONS).unwrap(), "DENY");
    let csp = headers
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("default-src 'self'"), "{csp}");
    assert!(csp.contains("script-src 'self'"), "{csp}");
}

#[tokio::test]
async fn host_allowlist_accepts_loopback_and_rejects_others() {
    let harness = harness();

    let ok = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/version")
                .header(header::HOST, "localhost:8888")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);

    let bad = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/version")
                .header(header::HOST, "evil.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::FORBIDDEN);
    let json = body_json(bad).await;
    assert_eq!(json["error"]["code"], "E_HOST");
}

#[tokio::test]
async fn missing_host_is_allowed_only_because_binding_is_loopback() {
    let harness = harness();
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/version")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn static_index_and_assets_are_served_without_cache() {
    let harness = harness();

    let index = harness.app.clone().oneshot(get("/")).await.unwrap();
    assert_eq!(index.status(), StatusCode::OK);
    assert_eq!(
        index.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/html"
    );
    assert_eq!(
        index.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-cache"
    );
    assert!(body_text(index).await.contains("<title>wc</title>"));

    let js = harness
        .app
        .clone()
        .oneshot(get("/js/main.js"))
        .await
        .unwrap();
    assert_eq!(js.status(), StatusCode::OK);
    let content_type = js
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(content_type.contains("javascript"), "{content_type}");
}

#[tokio::test]
async fn static_path_traversal_and_missing_files_are_404() {
    let harness = harness();
    for path in ["/../Cargo.toml", "/js/../../Cargo.toml", "/js/missing.js"] {
        let response = harness.app.clone().oneshot(get(path)).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "path={path}");
    }
}

#[tokio::test]
async fn sse_replays_history_then_streams_live_messages() {
    let harness = harness();
    let store = harness.state.store.clone();
    let writer = harness.state.writer.clone();

    store
        .create_session("s_sse", Some("sse"), None)
        .await
        .unwrap();
    for index in 1..=2 {
        writer
            .publish_ack(NewChannelMessage::new(
                "s_sse",
                Channel::System,
                "notice",
                "run_manager",
                serde_json::json!({ "code": "t", "text": format!("history-{index}"), "level": "info" }),
            ))
            .await
            .unwrap();
    }

    let response = harness
        .app
        .clone()
        .oneshot(get("/api/sessions/s_sse/events"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        content_type.starts_with("text/event-stream"),
        "{content_type}"
    );

    let mut stream = response.into_body().into_data_stream();

    // 回放：两条持久帧，id 依次为 1、2
    let first = next_frame(&mut stream).await;
    assert!(first.contains("id: 1"), "{first}");
    assert!(first.contains("event: system.notice"), "{first}");
    assert!(first.contains("history-1"), "{first}");

    let second = next_frame(&mut stream).await;
    assert!(second.contains("id: 2"), "{second}");
    assert!(second.contains("history-2"), "{second}");

    // 实时：落库成功后应通过广播送到同一条连接
    writer
        .publish_ack(NewChannelMessage::new(
            "s_sse",
            Channel::System,
            "notice",
            "run_manager",
            serde_json::json!({ "code": "t", "text": "live-3", "level": "info" }),
        ))
        .await
        .unwrap();
    let third = next_frame(&mut stream).await;
    assert!(third.contains("id: 3"), "{third}");
    assert!(third.contains("live-3"), "{third}");
}

#[tokio::test]
async fn sse_honours_last_event_id_and_rejects_unknown_session() {
    let harness = harness();
    let store = harness.state.store.clone();
    let writer = harness.state.writer.clone();
    store.create_session("s_sse", None, None).await.unwrap();
    for index in 1..=3 {
        writer
            .publish_ack(NewChannelMessage::new(
                "s_sse",
                Channel::System,
                "notice",
                "run_manager",
                serde_json::json!({ "text": format!("m{index}") }),
            ))
            .await
            .unwrap();
    }

    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions/s_sse/events")
                .header(header::HOST, "127.0.0.1:8888")
                .header("last-event-id", "2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let frame = next_frame(&mut stream).await;
    assert!(frame.contains("id: 3"), "只应补放 seq>2 的消息: {frame}");

    let missing = harness
        .app
        .clone()
        .oneshot(get("/api/sessions/s_nope/events"))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let json = body_json(missing).await;
    assert_eq!(json["error"]["code"], "E_NOT_FOUND");
}

#[tokio::test]
async fn sse_rejects_non_numeric_after_with_validation_error() {
    let harness = harness();
    harness
        .state
        .store
        .create_session("s_sse", None, None)
        .await
        .unwrap();
    let response = harness
        .app
        .clone()
        .oneshot(get("/api/sessions/s_sse/events?after=abc"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let json = body_json(response).await;
    assert_eq!(json["error"]["code"], "E_VALIDATION");
    assert_eq!(json["error"]["field"], "after");
}

async fn next_frame(stream: &mut axum::body::BodyDataStream) -> String {
    use futures_util::StreamExt;
    let chunk = tokio::time::timeout(Duration::from_secs(3), stream.next())
        .await
        .expect("SSE 帧应在超时前到达")
        .expect("SSE 流不应结束")
        .expect("SSE 帧读取不应出错");
    String::from_utf8_lossy(&chunk).to_string()
}

// ================================================================ M1

fn csrf(harness: &Harness) -> String {
    harness.state.csrf_token.clone()
}

fn post_json(harness: &Harness, path: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::HOST, "127.0.0.1:8888")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-wc-csrf", csrf(harness))
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn put_json(harness: &Harness, path: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("PUT")
        .uri(path)
        .header(header::HOST, "127.0.0.1:8888")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-wc-csrf", csrf(harness))
        .body(Body::from(body.to_string()))
        .unwrap()
}
fn patch_json(harness: &Harness, path: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("PATCH")
        .uri(path)
        .header(header::HOST, "127.0.0.1:8888")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-wc-csrf", csrf(harness))
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn delete_req(harness: &Harness, path: &str) -> Request<Body> {
    Request::builder()
        .method("DELETE")
        .uri(path)
        .header(header::HOST, "127.0.0.1:8888")
        .header("x-wc-csrf", csrf(harness))
        .body(Body::empty())
        .unwrap()
}

/// 测试用：把目录绑定为工作空间并返回 id（会话创建/改 cwd 只接受已绑定工作空间）。
async fn bind_workspace_for_test(harness: &Harness, dir: &std::path::Path) -> i64 {
    let root = wc_server::workspaces::normalize_dir_text(&dir.to_string_lossy());
    if let Ok(Some(row)) = harness.state.store.get_workspace_by_path(&root).await {
        return row.id;
    }
    let name = format!("ws_{}", root.replace([':', '/', '\\'], "_"));
    harness
        .state
        .store
        .create_workspace(wc_store::NewWorkspace {
            name,
            root_path: root,
            description: None,
        })
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn auth_me_returns_local_user_and_csrf_token() {
    let harness = harness();
    let response = harness
        .app
        .clone()
        .oneshot(get("/api/auth/me"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["user"]["name"], "local");
    assert_eq!(json["auth"], "auto");
    assert_eq!(json["loopback"], true);
    let token = json["csrfToken"].as_str().unwrap();
    assert_eq!(token.len(), 32);
    assert_eq!(token, harness.state.csrf_token);
}

#[tokio::test]
async fn write_requests_without_csrf_are_rejected() {
    let harness = harness();
    let request = Request::builder()
        .method("POST")
        .uri("/api/sessions")
        .header(header::HOST, "127.0.0.1:8888")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let response = harness.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let json = body_json(response).await;
    assert_eq!(json["error"]["code"], "E_CSRF");
}

#[tokio::test]
async fn cross_origin_write_is_rejected_even_with_valid_csrf() {
    let harness = harness();
    let request = Request::builder()
        .method("POST")
        .uri("/api/sessions")
        .header(header::HOST, "127.0.0.1:8888")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-wc-csrf", csrf(&harness))
        .header(header::ORIGIN, "http://evil.example.com")
        .body(Body::from("{}"))
        .unwrap();
    let response = harness.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let json = body_json(response).await;
    assert_eq!(json["error"]["code"], "E_ORIGIN");
}

#[tokio::test]
async fn same_origin_write_with_csrf_is_allowed() {
    let harness = harness();
    let request = Request::builder()
        .method("POST")
        .uri("/api/sessions")
        .header(header::HOST, "127.0.0.1:8888")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-wc-csrf", csrf(&harness))
        .header(header::ORIGIN, "http://127.0.0.1:8888")
        .body(Body::from(r#"{"title":"first"}"#))
        .unwrap();
    let response = harness.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let json = body_json(response).await;
    assert_eq!(json["session"]["title"], "first");
    assert_eq!(json["session"]["running"], false);
}

#[tokio::test]
async fn api_token_bearer_bypasses_csrf_but_not_host_check() {
    let mut harness = harness();
    // 写入 api-token 文件后重建状态。
    std::fs::write(&harness.state.paths.api_token, "test-token-123").unwrap();
    harness = rebuild(harness);
    assert!(harness.state.api_token.is_some());

    let request = Request::builder()
        .method("POST")
        .uri("/api/sessions")
        .header(header::HOST, "127.0.0.1:8888")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer test-token-123")
        .body(Body::from(r#"{"title":"by token"}"#))
        .unwrap();
    let response = harness.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    // 错的 token 仍然要 CSRF
    let bad = Request::builder()
        .method("POST")
        .uri("/api/sessions")
        .header(header::HOST, "127.0.0.1:8888")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer wrong-token")
        .body(Body::from("{}"))
        .unwrap();
    let response = harness.app.clone().oneshot(bad).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn session_crud_round_trip() {
    let harness = harness();

    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "demo" }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = body_json(created).await;
    let id = created["session"]["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("s_"), "{id}");

    let listed = harness
        .app
        .clone()
        .oneshot(get("/api/sessions"))
        .await
        .unwrap();
    let listed = body_json(listed).await;
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);

    let renamed = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/sessions/{id}"),
            json!({ "title": "新标题" }),
        ))
        .await
        .unwrap();
    assert_eq!(renamed.status(), StatusCode::OK);
    let renamed = body_json(renamed).await;
    assert_eq!(renamed["session"]["title"], "新标题");

    let missing = harness
        .app
        .clone()
        .oneshot(get("/api/sessions/s_missing"))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let missing = body_json(missing).await;
    assert_eq!(missing["error"]["code"], "E_NOT_FOUND");

    let deleted = harness
        .app
        .clone()
        .oneshot(delete_req(&harness, &format!("/api/sessions/{id}")))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let deleted = body_json(deleted).await;
    assert_eq!(deleted["deleted"], true);
}

#[tokio::test]
async fn create_session_with_missing_cwd_is_a_validation_error() {
    let harness = harness();
    let response = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "cwd": "/definitely/not/here/xyz" }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let json = body_json(response).await;
    assert_eq!(json["error"]["code"], "E_VALIDATION");
    assert_eq!(json["error"]["field"], "cwd");
}

#[tokio::test]
async fn model_profile_crud_validates_and_hides_secrets() {
    let harness = harness();

    // 本地 profile 缺少必需字段 → 400，逐字段错误
    let bad = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "local-bad",
                "protocol": "openai",
                "base_url": "http://127.0.0.1:8080/v1",
                "model": "m",
                "caps": { "cache": "none" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let bad = body_json(bad).await;
    assert_eq!(bad["error"]["code"], "E_VALIDATION");
    let fields: Vec<String> = bad["error"]["details"]["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|problem| problem["field"].as_str().unwrap().to_string())
        .collect();
    assert!(fields.contains(&"context_window".to_string()), "{fields:?}");
    assert!(fields.contains(&"caps.cache".to_string()), "{fields:?}");

    // 合法云端 profile
    let good = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "cloud",
                "protocol": "openai",
                "base_url": "https://api.example.com/v1",
                "model": "example-model",
                "api_key": "sk-secret-value",
                "context_window": 128000,
                "model_max_context": 128000,
                "caps": { "cache": "automatic" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(good.status(), StatusCode::CREATED);
    let body = body_text(good).await;
    assert!(
        !body.contains("sk-secret-value"),
        "响应不得回显明文密钥: {body}"
    );
    let good: Value = serde_json::from_str(&body).unwrap();
    let id = good["profile"]["id"].as_i64().unwrap();
    assert_eq!(good["profile"]["has_key"], true);

    // 列表：不含明文，active 为空
    let listed = harness
        .app
        .clone()
        .oneshot(get("/api/model-profiles"))
        .await
        .unwrap();
    let listed_text = body_text(listed).await;
    assert!(!listed_text.contains("sk-secret-value"));
    let listed: Value = serde_json::from_str(&listed_text).unwrap();
    assert_eq!(listed["profiles"].as_array().unwrap().len(), 1);
    assert!(listed["active"].is_null());

    // 激活
    let activated = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/model-profiles/{id}/activate"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(activated.status(), StatusCode::OK);
    let listed = harness
        .app
        .clone()
        .oneshot(get("/api/model-profiles"))
        .await
        .unwrap();
    let listed = body_json(listed).await;
    assert_eq!(listed["active"], "cloud");

    // 改名重复 → 400
    let dup = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "cloud",
                "protocol": "openai",
                "base_url": "https://api.example.com/v1",
                "model": "other",
                "context_window": 128000,
                "model_max_context": 128000
            }),
        ))
        .await
        .unwrap();
    assert_eq!(dup.status(), StatusCode::BAD_REQUEST);

    // 删除
    let deleted = harness
        .app
        .clone()
        .oneshot(delete_req(&harness, &format!("/api/model-profiles/{id}")))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let gone = harness
        .app
        .clone()
        .oneshot(delete_req(&harness, &format!("/api/model-profiles/{id}")))
        .await
        .unwrap();
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn posting_a_message_without_a_profile_reports_missing_profile() {
    let harness = harness();
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "t" }),
        ))
        .await
        .unwrap();
    let id = body_json(created).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let response = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{id}/messages"),
            json!({ "content": "hi" }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let json = body_json(response).await;
    assert_eq!(json["error"]["code"], "E_ROLE_PROFILE_MISSING");
}

#[tokio::test]
async fn empty_message_and_unknown_session_are_rejected() {
    let harness = harness();
    let created = harness
        .app
        .clone()
        .oneshot(post_json(&harness, "/api/sessions", json!({})))
        .await
        .unwrap();
    let id = body_json(created).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let empty = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{id}/messages"),
            json!({ "content": "   " }),
        ))
        .await
        .unwrap();
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
    let empty = body_json(empty).await;
    assert_eq!(empty["error"]["field"], "content");

    let missing = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions/s_nope/messages",
            json!({ "content": "hi" }),
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn followup_without_active_run_is_a_conflict() {
    let harness = harness();
    let created = harness
        .app
        .clone()
        .oneshot(post_json(&harness, "/api/sessions", json!({})))
        .await
        .unwrap();
    let id = body_json(created).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let response = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{id}/followup"),
            json!({ "content": "later" }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let json = body_json(response).await;
    assert_eq!(json["error"]["code"], "E_CONFLICT");
}

#[tokio::test]
async fn channel_endpoint_filters_by_channel_and_kind() {
    let harness = harness();
    harness
        .state
        .store
        .create_session("s_ch", None, None)
        .await
        .unwrap();
    let writer = harness.state.writer.clone();
    writer
        .publish_ack(NewChannelMessage::new(
            "s_ch",
            Channel::Plan,
            "task.created",
            "plan_manager",
            json!({ "task_id": "T1" }),
        ))
        .await
        .unwrap();
    writer
        .publish_ack(NewChannelMessage::new(
            "s_ch",
            Channel::System,
            "notice",
            "run_manager",
            json!({ "code": "t", "text": "hi", "level": "info" }),
        ))
        .await
        .unwrap();

    let all = harness
        .app
        .clone()
        .oneshot(get("/api/sessions/s_ch/channel"))
        .await
        .unwrap();
    let all = body_json(all).await;
    assert_eq!(all["count"], 2);
    assert_eq!(all["next_after"], 2);

    let plan = harness
        .app
        .clone()
        .oneshot(get("/api/sessions/s_ch/channel?channel=plan"))
        .await
        .unwrap();
    let plan = body_json(plan).await;
    assert_eq!(plan["count"], 1);
    assert_eq!(plan["messages"][0]["kind"], "task.created");

    let after = harness
        .app
        .clone()
        .oneshot(get("/api/sessions/s_ch/channel?after=1"))
        .await
        .unwrap();
    let after = body_json(after).await;
    assert_eq!(after["count"], 1);
    assert_eq!(after["messages"][0]["seq"], 2);

    let bad = harness
        .app
        .clone()
        .oneshot(get("/api/sessions/s_ch/channel?channel=nope"))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
}

// ---------------------------------------------------------------- 端到端

/// 启动一个 OpenAI 兼容的 mock 服务，固定返回一段 SSE。
async fn start_mock_provider(sse_body: &'static str) -> String {
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move || async move {
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                sse_body,
            )
                .into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

fn rebuild(harness: Harness) -> Harness {
    let state = Arc::new(AppState::new(
        harness.state.server.clone(),
        harness.state.paths.clone(),
        harness.state.store.clone(),
        harness.state.writer.clone(),
        harness.state.bus.clone(),
        harness.state.deltas.clone(),
        SecretBox::new(&[7u8; 32]),
        harness.state.csrf_token.clone(),
    ));
    let app = router(state.clone());
    Harness {
        app,
        state,
        _dir: harness._dir,
    }
}

async fn poll_channel(harness: &Harness, session_id: &str, needle: &str) -> Vec<Value> {
    for _ in 0..100 {
        let response = harness
            .app
            .clone()
            .oneshot(get(&format!(
                "/api/sessions/{session_id}/channel?limit=200"
            )))
            .await
            .unwrap();
        let json = body_json(response).await;
        let messages = json["messages"].as_array().cloned().unwrap_or_default();
        if messages
            .iter()
            .any(|message| message["kind"].as_str() == Some(needle))
        {
            return messages;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("等待通道事件 {needle} 超时");
}

#[tokio::test]
async fn end_to_end_run_streams_and_completes_through_http() {
    let harness = harness();
    disable_planning(&harness).await;
    let base_url = start_mock_provider(concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello \"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"world\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":2},\"choices\":[]}\n\n",
        "data: [DONE]\n\n",
    ))
    .await;

    // 建本地 profile（无密钥）+ 激活
    let profile = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "local-mock",
                "protocol": "openai",
                "preset": "llama_cpp",
                "base_url": base_url,
                "model": "mock-model",
                "context_window": 32768,
                "model_max_context": 32768,
                "caps": { "cache": "automatic" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        profile.status(),
        StatusCode::CREATED,
        "{}",
        body_text(profile).await
    );

    let listed = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/model-profiles"))
            .await
            .unwrap(),
    )
    .await;
    let id = listed["profiles"][0]["id"].as_i64().unwrap();
    harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/model-profiles/{id}/activate"),
            json!({}),
        ))
        .await
        .unwrap();

    // 连通性测试
    let test = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/model-profiles/{id}/test"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(test.status(), StatusCode::OK);
    let test = body_json(test).await;
    assert_eq!(test["report"]["ok"], true, "{test}");
    assert!(test["report"]["first_byte_ms"].is_u64());

    // 建会话（工作目录用临时目录）并发消息
    let workdir = harness.state.paths.home.join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "e2e", "workspace_id": bind_workspace_for_test(&harness, &workdir).await }),
        ))
        .await
        .unwrap();
    let session_id = body_json(created).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let posted = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/messages"),
            json!({ "content": "say hello" }),
        ))
        .await
        .unwrap();
    assert_eq!(
        posted.status(),
        StatusCode::CREATED,
        "{}",
        body_text(posted).await
    );

    let messages = poll_channel(&harness, &session_id, "done").await;
    let kinds: Vec<&str> = messages
        .iter()
        .filter_map(|message| message["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"run.state"), "{kinds:?}");
    assert!(kinds.contains(&"role.call"), "{kinds:?}");
    assert!(kinds.contains(&"done"), "{kinds:?}");

    let done = messages.iter().find(|m| m["kind"] == "done").unwrap();
    assert_eq!(done["payload"]["outcome"], "completed");
    assert_eq!(done["payload"]["usage"]["input"], 12);
    assert_eq!(done["payload"]["usage"]["output"], 2);

    // 消息：用户 + 助手回复 + 完成报告
    let history = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/messages")))
            .await
            .unwrap(),
    )
    .await;
    let rows = history["messages"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "{history}");
    assert_eq!(rows[0]["role"], "user");
    assert_eq!(rows[1]["role"], "assistant");
    assert_eq!(rows[1]["content"]["text"], "hello world");
    // 完成报告消息：kind + 结构化载荷齐全（前端据此渲染报告卡片）
    assert_eq!(rows[2]["role"], "assistant");
    assert_eq!(rows[2]["content"]["kind"], "run_report");
    assert_eq!(rows[2]["content"]["report"]["outcome"], "completed");
    assert!(rows[2]["content"]["report"]["conclusion"]
        .as_str()
        .unwrap()
        .contains("运行已完成"));

    // 会话状态：active_run_id 释放、running=false
    let session = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}")))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(session["session"]["running"], false);
    assert!(session["session"]["active_run_id"].is_null());
}

#[tokio::test]
async fn session_report_endpoint_regenerates_report_for_history() {
    let harness = harness();
    disable_planning(&harness).await;
    let base_url = start_mock_provider(concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello \"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"world\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    ))
    .await;
    let profile = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "local-mock-report",
                "protocol": "openai",
                "preset": "llama_cpp",
                "base_url": base_url,
                "model": "mock-model",
                "context_window": 32768,
                "model_max_context": 32768,
                "caps": { "cache": "automatic" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(profile.status(), StatusCode::CREATED, "{}", body_text(profile).await);
    let profile_id = body_json(profile).await["profile"]["id"]
        .as_i64()
        .unwrap();
    harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/model-profiles/{profile_id}/activate"),
            json!({}),
        ))
        .await
        .unwrap();

    let workdir = harness.state.paths.home.join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "report", "workspace_id": bind_workspace_for_test(&harness, &workdir).await }),
        ))
        .await
        .unwrap();
    let session_id = body_json(created).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let posted = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/messages"),
            json!({ "content": "say hello" }),
        ))
        .await
        .unwrap();
    assert_eq!(posted.status(), StatusCode::CREATED, "{}", body_text(posted).await);
    poll_channel(&harness, &session_id, "done").await;

    // 补生成报告：确定性汇总已落库数据，不额外调用模型
    let regenerated = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/report"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(
        regenerated.status(),
        StatusCode::CREATED,
        "{}",
        body_text(regenerated).await
    );
    let regenerated = body_json(regenerated).await;
    assert_eq!(regenerated["kind"], "run_report");
    assert_eq!(regenerated["report"]["regenerated"], true);
    assert_eq!(regenerated["report"]["outcome"], "completed");
    assert_eq!(regenerated["report"]["objective"], "say hello");
    assert!(regenerated["report"]["conclusion"]
        .as_str()
        .unwrap()
        .contains("运行已完成"));
    assert!(regenerated["message_id"].is_i64());

    // 消息列表里现在有两条报告消息（原运行 + 补生成），都能渲染成卡片
    let history = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/messages")))
            .await
            .unwrap(),
    )
    .await;
    let rows = history["messages"].as_array().unwrap();
    let reports: Vec<_> = rows
        .iter()
        .filter(|row| row["content"]["kind"] == "run_report")
        .collect();
    assert_eq!(reports.len(), 2, "{history}");
    assert_eq!(reports[1]["content"]["report"]["regenerated"], true);
}

#[tokio::test]
async fn asset_graph_endpoint_aggregates_assets_facts_and_groups() {
    let harness = harness();
    // 两个资产：只有一个进资产组
    let in_group = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/assets",
                json!({ "kind": "endpoint", "value": "https://example.com/admin", "label": "管理后台" }),
            ))
            .await
            .unwrap(),
    )
    .await;
    let asset_id = in_group["asset"]["id"].as_str().unwrap().to_string();
    let fact = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/assets/{asset_id}/facts"),
            json!({ "fact_type": "fingerprint", "value": "nginx/1.24" }),
        ))
        .await
        .unwrap();
    assert_eq!(fact.status(), StatusCode::CREATED);
    let other = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/assets",
                json!({ "kind": "ip", "value": "10.9.9.9" }),
            ))
            .await
            .unwrap(),
    )
    .await;
    let other_id = other["asset"]["id"].as_str().unwrap().to_string();

    // 全库视图：两个资产 + 资产事实
    let graph = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/asset-graph"))
            .await
            .unwrap(),
    )
    .await;
    let assets = graph["assets"].as_array().unwrap();
    assert_eq!(assets.len(), 2, "{graph}");
    let asset_facts = graph["asset_facts"].as_array().unwrap();
    assert_eq!(asset_facts.len(), 1, "{graph}");
    assert_eq!(asset_facts[0]["asset_id"], asset_id);
    assert_eq!(asset_facts[0]["value"], "nginx/1.24");
    assert!(graph["groups"].is_array());
    assert!(graph["anchors"].is_array());
    assert!(graph["facts"].is_array());
    assert!(graph["edges"].is_array());

    // 按资产组过滤：只返回组内资产及其事实
    let group = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/asset-groups",
                json!({ "name": "图组" }),
            ))
            .await
            .unwrap(),
    )
    .await;
    let group_id = group["group"]["id"].as_str().unwrap().to_string();
    harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            &format!("/api/asset-groups/{group_id}/members"),
            json!({ "asset_ids": [asset_id] }),
        ))
        .await
        .unwrap();
    let filtered = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/asset-graph?group_ids={group_id}")))
            .await
            .unwrap(),
    )
    .await;
    let filtered_assets = filtered["assets"].as_array().unwrap();
    assert_eq!(filtered_assets.len(), 1, "{filtered}");
    assert_eq!(filtered_assets[0]["id"], asset_id);
    assert!(!filtered_assets.iter().any(|asset| asset["id"] == other_id));
    assert_eq!(filtered["asset_facts"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["selected_groups"], json!([group_id]));
}

#[tokio::test]
async fn sse_streams_transient_delta_frames_without_event_id() {
    let harness = harness();
    disable_planning(&harness).await;
    let base_url = start_mock_provider(concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"streamed\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    ))
    .await;

    // profile + 会话
    let created_profile = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "local-mock",
                "protocol": "openai",
                "preset": "llama_cpp",
                "base_url": base_url,
                "model": "mock-model",
                "context_window": 32768,
                "model_max_context": 32768,
                "caps": { "cache": "automatic" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(created_profile.status(), StatusCode::CREATED);
    let listed = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/model-profiles"))
            .await
            .unwrap(),
    )
    .await;
    let profile_id = listed["profiles"][0]["id"].as_i64().unwrap();
    harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/model-profiles/{profile_id}/activate"),
            json!({}),
        ))
        .await
        .unwrap();

    let workdir = harness.state.paths.home.join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    let session_id = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/sessions",
                json!({ "workspace_id": bind_workspace_for_test(&harness, &workdir).await }),
            ))
            .await
            .unwrap(),
    )
    .await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 先建立 SSE 连接
    let response = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/sessions/{session_id}/events")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();

    tokio::time::sleep(Duration::from_millis(100)).await;

    let posted = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/messages"),
            json!({ "content": "stream please" }),
        ))
        .await
        .unwrap();
    assert_eq!(posted.status(), StatusCode::CREATED);

    // 收集若干帧，直到看到 delta 帧
    let mut saw_delta = false;
    let mut delta_text = String::new();
    for _ in 0..12 {
        let frame = match tokio::time::timeout(Duration::from_secs(3), stream.next()).await {
            Ok(Some(Ok(chunk))) => String::from_utf8_lossy(&chunk).to_string(),
            _ => break,
        };
        if frame.contains("event: execution.delta") {
            saw_delta = true;
            // delta 帧不带 `id:` 行（否则会污染 Last-Event-ID）
            assert!(
                !frame.lines().any(|line| line.starts_with("id:")),
                "delta 帧不得带 id: {frame}"
            );
            delta_text.push_str(&frame);
        }
        if frame.contains("event: system.done") {
            break;
        }
    }
    assert!(saw_delta, "应收到 execution.delta 瞬时帧");
    assert!(
        delta_text.contains("streamed"),
        "增量内容缺失: {delta_text}"
    );
}

// ================================================================ M2

#[tokio::test]
async fn settings_endpoint_lists_registry_items_and_validates_writes() {
    let harness = harness();

    let listed = harness
        .app
        .clone()
        .oneshot(get("/api/settings"))
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let listed = body_json(listed).await;
    let items = listed["items"].as_array().unwrap();
    assert!(items.len() >= 18, "设置项数量: {}", items.len());
    let percent = items
        .iter()
        .find(|item| item["key"] == "context.compaction.percent")
        .expect("应包含压缩阈值设置");
    assert_eq!(percent["value"], 80);
    assert_eq!(percent["default"], 80);
    assert_eq!(percent["source"], "default");
    assert_eq!(percent["kind"], "int");
    assert_eq!(percent["min"], 1);
    assert_eq!(percent["max"], 95);
    assert!(!percent["description"].as_str().unwrap().is_empty());

    // 写一个合法补丁
    let updated = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": { "context.compaction.percent": 70, "tools.digest_enabled": true } }),
        ))
        .await
        .unwrap();
    assert_eq!(updated.status(), StatusCode::OK);
    let updated = body_json(updated).await;
    let percent = updated["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["key"] == "context.compaction.percent")
        .unwrap()
        .clone();
    assert_eq!(percent["value"], 70);
    assert_eq!(percent["source"], "db");

    // 越界 → 400 + 逐字段错误
    let bad = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": { "context.compaction.percent": 99 } }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let bad = body_json(bad).await;
    assert_eq!(bad["error"]["code"], "E_VALIDATION");
    assert_eq!(bad["error"]["field"], "context.compaction.percent");

    // 未知键 / 类型不对
    for patch in [
        json!({ "patch": { "nope.key": 1 } }),
        json!({ "patch": { "tools.digest_enabled": "yes" } }),
    ] {
        let response = harness
            .app
            .clone()
            .oneshot(put_json(&harness, "/api/settings", patch))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    // 交叉校验：percent 不能大于 hard_trim_percent
    let conflict = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": {
                "context.compaction.percent": 90,
                "context.compaction.hard_trim_percent": 80
            } }),
        ))
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::BAD_REQUEST);

    // 缺 patch 字段
    let missing = harness
        .app
        .clone()
        .oneshot(put_json(&harness, "/api/settings", json!({})))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn roles_endpoint_validates_bindings_and_reports_chains() {
    let harness = harness();

    // 先建两个 profile
    for (name, base) in [
        ("cloud", "https://api.example.com/v1"),
        ("local", "http://127.0.0.1:8080/v1"),
    ] {
        let body = if name == "local" {
            json!({
                "name": name,
                "protocol": "openai",
                "preset": "llama_cpp",
                "base_url": base,
                "model": "local-model",
                "context_window": 32768,
                "model_max_context": 32768,
                "caps": { "cache": "automatic" }
            })
        } else {
            json!({
                "name": name,
                "protocol": "openai",
                "base_url": base,
                "model": "cloud-model",
                "api_key": "sk-x",
                "context_window": 128000,
                "model_max_context": 128000,
                "caps": { "cache": "automatic" }
            })
        };
        let created = harness
            .app
            .clone()
            .oneshot(post_json(&harness, "/api/model-profiles", body))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
    }

    // 绑一个不存在的 profile → 400
    let bad = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/roles",
            json!({ "bindings": [
                { "role": "executor", "profile": "ghost", "fallbacks": [] }
            ] }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let bad = body_json(bad).await;
    assert_eq!(bad["error"]["field"], "roles.executor.profile");

    // 逐字段错误里应指出是哪个 profile\n    assert_eq!(bad["error"]["details"]["problems"][0]["field"], "roles.executor.profile");

    // 合法绑定：executor=cloud，compactor=local，digest=local
    let ok = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/roles",
            json!({ "bindings": [
                { "role": "executor", "profile": "cloud", "temperature": 0.2, "fallbacks": [] },
                { "role": "compactor", "profile": "local", "temperature": 0.0, "fallbacks": ["cloud"] },
                { "role": "digest", "profile": "local", "fallbacks": [] }
            ] }),
        ))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK, "{}", body_text(ok).await);

    let listed = harness
        .app
        .clone()
        .oneshot(get("/api/roles"))
        .await
        .unwrap();
    let listed = body_json(listed).await;
    assert_eq!(listed["bindings"].as_array().unwrap().len(), 3);
    assert_eq!(listed["roles"].as_array().unwrap().len(), 7);
    let chains = listed["chains"].as_array().unwrap();
    let compactor = chains
        .iter()
        .find(|chain| chain["role"] == "compactor")
        .unwrap();
    assert_eq!(
        compactor["chain"],
        json!(["local", "cloud"]),
        "compactor 链应是自身 + fallback"
    );
    let executor = chains
        .iter()
        .find(|chain| chain["role"] == "executor")
        .unwrap();
    assert_eq!(executor["chain"], json!(["cloud"]));
    // 未绑定的角色（如 planner）兜底到 executor
    let planner = chains
        .iter()
        .find(|chain| chain["role"] == "planner")
        .unwrap();
    assert_eq!(planner["chain"], json!(["cloud"]));
    // profile 列表带 is_local 标记
    let local_profile = listed["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|profile| profile["name"] == "local")
        .unwrap();
    assert_eq!(local_profile["is_local"], true);
}

#[tokio::test]
async fn usage_endpoint_reports_role_rows_and_local_share_after_a_run() {
    let harness = harness();
    disable_planning(&harness).await;
    let base_url = start_mock_provider(concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":5},\"choices\":[]}\n\n",
        "data: [DONE]\n\n",
    ))
    .await;

    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "local-mock",
                "protocol": "openai",
                "preset": "llama_cpp",
                "base_url": base_url,
                "model": "qwen3-coder",
                "context_window": 32768,
                "model_max_context": 32768,
                "caps": { "cache": "automatic" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = body_json(created).await;
    let profile_id = created["profile"]["id"].as_i64().unwrap();
    harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/model-profiles/{profile_id}/activate"),
            json!({}),
        ))
        .await
        .unwrap();

    let workdir = harness.state.paths.home.join("work-usage");
    std::fs::create_dir_all(&workdir).unwrap();
    let session_id = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/sessions",
                json!({ "workspace_id": bind_workspace_for_test(&harness, &workdir).await }),
            ))
            .await
            .unwrap(),
    )
    .await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let posted = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/messages"),
            json!({ "content": "say hi" }),
        ))
        .await
        .unwrap();
    assert_eq!(posted.status(), StatusCode::CREATED);
    poll_channel(&harness, &session_id, "done").await;

    let usage = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/usage?session_id={session_id}")))
        .await
        .unwrap();
    assert_eq!(usage.status(), StatusCode::OK);
    let usage = body_json(usage).await;
    let rows = usage["rows"].as_array().unwrap();
    let executor = rows
        .iter()
        .find(|row| row["role"] == "executor")
        .expect("应有 executor 用量行");
    assert_eq!(executor["is_local"], true);
    assert_eq!(executor["input_tokens"], 50);
    assert_eq!(executor["output_tokens"], 5);
    assert_eq!(executor["calls"], 1);
    assert_eq!(usage["local_percent"], 100.0);
    assert_eq!(usage["totals"]["calls"], 1);
    assert_eq!(usage["totals"]["input_tokens"], 50);
    // qwen3-coder 在目录里但未定价 → cost 不记成 0（用 0.0 的汇总是 SUM 的结果）
    assert!(usage["totals"]["cost_usd"].is_number());
}

// ================================================================ M3

/// 启动一个返回固定 SSE 的 mock，并把 sse 字符串包成可复用的闭包。
async fn start_mock_sse(body: String) -> String {
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move || {
            let body = body.clone();
            async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

fn sse_text(text: &str) -> String {
    format!(
        "data: {}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n",
        serde_json::json!({ "choices": [{ "delta": { "content": text } }] })
    )
}

#[tokio::test]
async fn plan_evidence_export_and_replay_work_after_a_planned_run() {
    let harness = harness();
    // 这个用例验证父运行自己执行计划节点，关闭子代理避免 work 节点被自动派生
    let _ = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": { "subagents.enabled": false } }),
        ))
        .await;

    // planner 返回一份单节点计划（work，无验收）；executor 返回一段文本
    let plan_json = serde_json::json!({
        "objective": "打个招呼",
        "nodes": [{ "id": "T1", "title": "直接回答", "depends_on": [] }]
    })
    .to_string();
    let planner_url = start_mock_sse(sse_text(&plan_json)).await;
    let executor_url = start_mock_sse(sse_text("你好，我是 executor")).await;

    // 两个 profile
    for (name, url) in [("planner-mock", &planner_url), ("exec-mock", &executor_url)] {
        let created = harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/model-profiles",
                json!({
                    "name": name,
                    "protocol": "openai",
                    "preset": "llama_cpp",
                    "base_url": url,
                    "model": format!("{name}-model"),
                    "context_window": 32768,
                    "model_max_context": 32768,
                    "caps": { "cache": "automatic" }
                }),
            ))
            .await
            .unwrap();
        assert_eq!(
            created.status(),
            StatusCode::CREATED,
            "{}",
            body_text(created).await
        );
    }

    // 绑定 executor / planner 并打开 planning
    let roles = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/roles",
            json!({ "bindings": [
                { "role": "executor", "profile": "exec-mock", "fallbacks": [] },
                { "role": "planner", "profile": "planner-mock", "fallbacks": [] }
            ] }),
        ))
        .await
        .unwrap();
    assert_eq!(roles.status(), StatusCode::OK, "{}", body_text(roles).await);

    let settings = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": { "planning.enabled": true } }),
        ))
        .await
        .unwrap();
    assert_eq!(settings.status(), StatusCode::OK);

    // 建会话并发消息
    let workdir = harness.state.paths.home.join("work-m3");
    std::fs::create_dir_all(&workdir).unwrap();
    let session_id = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/sessions",
                json!({ "title": "m3", "workspace_id": bind_workspace_for_test(&harness, &workdir).await }),
            ))
            .await
            .unwrap(),
    )
    .await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let posted = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/messages"),
            json!({ "content": "打个招呼" }),
        ))
        .await
        .unwrap();
    assert_eq!(
        posted.status(),
        StatusCode::CREATED,
        "{}",
        body_text(posted).await
    );
    let posted = body_json(posted).await;
    let run_id = posted["run_id"].as_str().unwrap().to_string();

    let messages = poll_channel(&harness, &session_id, "done").await;
    let kinds: Vec<&str> = messages
        .iter()
        .filter_map(|message| message["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"task.created"), "{kinds:?}");
    assert!(kinds.contains(&"instruction.issued"), "{kinds:?}");
    assert!(kinds.contains(&"summary"), "{kinds:?}");
    assert!(!kinds.contains(&"evaluation.result"), "净切后不得有评估事件");
    assert!(!kinds.contains(&"goal.outcome"), "净切后不得有 goal 评估事件");

    // /plan：节点 done
    let plan = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/sessions/{session_id}/plan")))
        .await
        .unwrap();
    assert_eq!(plan.status(), StatusCode::OK);
    let plan = body_json(plan).await;
    assert_eq!(plan["plan"]["objective"], "打个招呼");
    assert_eq!(plan["plan"]["nodes"][0]["node_key"], "T1");
    assert_eq!(plan["plan"]["nodes"][0]["status"], "done");
    assert!(plan.get("revisions").is_none(), "净切后计划接口不再返回 revisions");
    // 压缩记录（只有执行管理器判定）
    assert!(
        plan["compactions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["manager"] == "execution"),
        "{}",
        plan["compactions"]
    );

    // /runs/{id}/replay
    let replay = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/runs/{run_id}/replay")))
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay = body_json(replay).await;
    assert!(!replay["channel"].as_array().unwrap().is_empty());
    assert_eq!(replay["run"]["status"], "completed");

    // 直接写一条证据，验证列表与原文读取
    let evidence = harness
        .state
        .store
        .write_evidence(
            &harness.state.paths.evidence_dir,
            wc_store::NewEvidence {
                node_key: None,
                session_id: session_id.clone(),
                run_id: Some(run_id.clone()),
                tool_call_id: None,
                kind: "test".into(),
                bytes: b"evidence body".to_vec(),
                mime: Some("text/plain".into()),
                meta_json: None,
            },
        )
        .await
        .unwrap();

    let listed = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/sessions/{session_id}/evidence")))
        .await
        .unwrap();
    let listed = body_json(listed).await;
    let listed_evidence = listed["evidence"].as_array().unwrap();
    assert!(!listed_evidence.is_empty());
    assert!(
        listed_evidence.iter().any(|item| item["id"] == evidence.id),
        "证据列表应包含刚写入的证据"
    );

    let raw = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/evidence/{}/raw", evidence.id)))
        .await
        .unwrap();
    assert_eq!(raw.status(), StatusCode::OK);
    assert_eq!(body_text(raw).await, "evidence body");

    let missing_raw = harness
        .app
        .clone()
        .oneshot(get("/api/evidence/ev_missing/raw"))
        .await
        .unwrap();
    assert_eq!(missing_raw.status(), StatusCode::NOT_FOUND);

    // /export：zip 字节 + 落盘文件
    let exported = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/export"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(exported.status(), StatusCode::OK);
    assert_eq!(
        exported.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/zip"
    );
    let bytes = exported.into_body().collect().await.unwrap().to_bytes();
    assert!(bytes.starts_with(b"PK"), "导出应是 zip 格式");
    assert!(bytes.len() > 200);
    // 归档里应当有 manifest 与 transcript
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("manifest.json"), "{text:.200}");
    let exports: Vec<_> = std::fs::read_dir(&harness.state.paths.exports_dir)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert_eq!(exports.len(), 1, "导出应同时在 data/exports 下落一份");
}

#[tokio::test]
async fn plan_endpoint_is_empty_before_any_plan_and_404_for_unknown_session() {
    let harness = harness();
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "no plan" }),
        ))
        .await
        .unwrap();
    let id = body_json(created).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let plan = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/sessions/{id}/plan")))
        .await
        .unwrap();
    assert_eq!(plan.status(), StatusCode::OK);
    let plan = body_json(plan).await;
    assert!(plan["plan"].is_null());
    assert_eq!(plan["compactions"].as_array().unwrap().len(), 0);
    assert!(plan.get("evaluations").is_none(), "净切后不再返回 evaluations");

    let missing = harness
        .app
        .clone()
        .oneshot(get("/api/sessions/s_missing/plan"))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

// ================================================================ M4：鉴权（setup / login / 会话 cookie / 限速）

fn login_harness(setup_token: Option<&str>, api_token: Option<&str>) -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let web = dir.path().join("web");
    std::fs::create_dir_all(web.join("js")).unwrap();
    std::fs::write(web.join("index.html"), "<!doctype html><title>wc</title>ok").unwrap();

    let paths = Paths::resolve(Some(dir.path()), Some(&web), &|_| None).unwrap();
    paths.ensure().unwrap();
    if let Some(token) = setup_token {
        std::fs::write(&paths.setup_token, token).unwrap();
    }
    if let Some(token) = api_token {
        std::fs::write(&paths.api_token, token).unwrap();
    }

    let db = Db::open(&paths.db_file).unwrap();
    db.run_sync(migrations::apply).unwrap();
    let store = Arc::new(SqliteStore::new(db));
    let bus = ChannelBus::new(64);
    let writer = ChannelWriter::spawn(store.clone(), bus.clone());

    let server = ResolvedServer {
        host: "127.0.0.1".into(),
        port: 8888,
        bind_addr: "127.0.0.1:8888".into(),
        allowed_hosts: vec![],
        auth_mode: AuthMode::Required,
        port_source: Source::Default,
        host_source: Source::Default,
    };
    let state = Arc::new(AppState::new(
        server,
        paths,
        store,
        writer,
        bus,
        DeltaBus::new(64),
        SecretBox::new(&[7u8; 32]),
        derive_csrf_token_from_key(&[7u8; 32]),
    ));
    let app = router(state.clone());
    Harness {
        app,
        state,
        _dir: dir,
    }
}

fn cookie_of(response: &axum::response::Response) -> String {
    response
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .to_string()
}

fn get_with_cookie(path: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .uri(path)
        .header(header::HOST, "127.0.0.1:8888")
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap()
}

fn post_with_cookie(harness: &Harness, path: &str, body: Value, cookie: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::HOST, "127.0.0.1:8888")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-wc-csrf", csrf(harness))
        .header(header::COOKIE, cookie)
        .body(Body::from(body.to_string()))
        .unwrap()
}

const SETUP_TOKEN: &str = "setup-token-for-tests";

async fn do_setup(harness: &Harness) -> String {
    let response = harness
        .app
        .clone()
        .oneshot(post_json(
            harness,
            "/api/setup",
            json!({ "username": "admin", "password": "correct-horse-1", "setup_token": SETUP_TOKEN }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED, "setup 应成功");
    cookie_of(&response)
}

#[tokio::test]
async fn auth_required_mode_blocks_api_but_allows_public_paths() {
    let harness = login_harness(Some(SETUP_TOKEN), None);

    let me = harness
        .app
        .clone()
        .oneshot(get("/api/auth/me"))
        .await
        .unwrap();
    assert_eq!(me.status(), StatusCode::OK);
    let me = body_json(me).await;
    assert_eq!(me["auth_required"], true);
    assert_eq!(me["authenticated"], false);
    assert_eq!(me["needs_setup"], true);
    assert!(me["user"].is_null());
    assert!(me["csrfToken"].as_str().is_some_and(|t| t.len() == 32));

    // 静态资源与公开端点在未登录时可用
    let index = harness
        .app
        .clone()
        .oneshot(get("/index.html"))
        .await
        .unwrap();
    assert_eq!(index.status(), StatusCode::OK);
    let health = harness
        .app
        .clone()
        .oneshot(get("/api/health"))
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);

    // 受保护端点 401
    let sessions = harness
        .app
        .clone()
        .oneshot(get("/api/sessions"))
        .await
        .unwrap();
    assert_eq!(sessions.status(), StatusCode::UNAUTHORIZED);
    let json = body_json(sessions).await;
    assert_eq!(json["error"]["code"], "E_UNAUTHORIZED");

    // 写请求同样 401（先于 CSRF 校验）
    let denied = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "x" }),
        ))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn api_responses_carry_no_store_and_security_headers() {
    let harness = harness();
    let response = harness
        .app
        .clone()
        .oneshot(get("/api/version"))
        .await
        .unwrap();
    let headers = response.headers();
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(
        headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    let csp = headers
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("form-action 'self'"), "{csp}");
}

#[tokio::test]
async fn setup_needs_token_and_creates_admin_session() {
    let harness = login_harness(Some(SETUP_TOKEN), None);

    // 错的 setup token
    let wrong = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/setup",
            json!({ "username": "admin", "password": "correct-horse-1", "setup_token": "nope" }),
        ))
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(wrong).await["error"]["code"], "E_BAD_CREDENTIALS");

    // 口令太短
    let short = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/setup",
            json!({ "username": "admin", "password": "short", "setup_token": SETUP_TOKEN }),
        ))
        .await
        .unwrap();
    assert_eq!(short.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(short).await["error"]["field"], "password");

    // 正常 setup
    let response = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/setup",
            json!({ "username": "admin", "password": "correct-horse-1", "setup_token": SETUP_TOKEN }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let set_cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("SameSite=Strict"), "{set_cookie}");
    let cookie = cookie_of(&response);

    // setup token 文件被消费
    assert!(
        !harness.state.paths.setup_token.exists(),
        "一次性令牌应被删除"
    );

    // 带 cookie 可访问受保护端点
    let sessions = harness
        .app
        .clone()
        .oneshot(get_with_cookie("/api/sessions", &cookie))
        .await
        .unwrap();
    assert_eq!(sessions.status(), StatusCode::OK);

    let me = harness
        .app
        .clone()
        .oneshot(get_with_cookie("/api/auth/me", &cookie))
        .await
        .unwrap();
    let me = body_json(me).await;
    assert_eq!(me["authenticated"], true);
    assert_eq!(me["via"], "session");
    assert_eq!(me["user"]["name"], "admin");
    assert_eq!(me["needs_setup"], false);

    // 再次 setup 被拒
    let again = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/setup",
            json!({ "username": "other", "password": "correct-horse-2", "setup_token": SETUP_TOKEN }),
        ))
        .await
        .unwrap();
    assert!(again.status().is_client_error());
    assert_eq!(body_json(again).await["error"]["code"], "E_SETUP_DONE");
}

#[tokio::test]
async fn login_verifies_password_issues_cookie_and_logout_invalidates_it() {
    let harness = login_harness(Some(SETUP_TOKEN), None);
    let _ = do_setup(&harness).await;

    // 密码错误 → 401 E_BAD_CREDENTIALS
    let wrong = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/auth/login",
            json!({ "username": "admin", "password": "wrong-password-1" }),
        ))
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(wrong).await["error"]["code"], "E_BAD_CREDENTIALS");

    // 正确密码 → 200 + cookie
    let ok = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/auth/login",
            json!({ "username": "admin", "password": "correct-horse-1" }),
        ))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let cookie = cookie_of(&ok);
    assert!(
        cookie.starts_with("wc_session=") && cookie.len() > 20,
        "{cookie}"
    );

    let sessions = harness
        .app
        .clone()
        .oneshot(get_with_cookie("/api/sessions", &cookie))
        .await
        .unwrap();
    assert_eq!(sessions.status(), StatusCode::OK);

    // 登出：cookie 失效 + Set-Cookie 清空
    let logout = harness
        .app
        .clone()
        .oneshot(post_with_cookie(
            &harness,
            "/api/auth/logout",
            json!({}),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::OK);
    let cleared = logout
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(cleared.contains("Max-Age=0"), "{cleared}");

    let after = harness
        .app
        .clone()
        .oneshot(get_with_cookie("/api/sessions", &cookie))
        .await
        .unwrap();
    assert_eq!(
        after.status(),
        StatusCode::UNAUTHORIZED,
        "登出后旧 cookie 不再生效"
    );
}

#[tokio::test]
async fn login_is_rate_limited_after_five_failures() {
    let harness = login_harness(Some(SETUP_TOKEN), None);
    let _ = do_setup(&harness).await;

    for attempt in 0..5 {
        let response = harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/auth/login",
                json!({ "username": "admin", "password": "wrong-password-1" }),
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "第 {} 次应 401",
            attempt + 1
        );
    }

    // 第 6 次即使密码正确也被限速
    let limited = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/auth/login",
            json!({ "username": "admin", "password": "correct-horse-1" }),
        ))
        .await
        .unwrap();
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(limited.headers().contains_key(header::RETRY_AFTER));
    let json = body_json(limited).await;
    assert_eq!(json["error"]["code"], "E_RATE_LIMITED");
}

#[tokio::test]
async fn bearer_api_token_works_in_password_mode() {
    let harness = login_harness(Some(SETUP_TOKEN), Some("my-local-api-token"));
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions")
                .header(header::HOST, "127.0.0.1:8888")
                .header(header::AUTHORIZATION, "Bearer my-local-api-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let me = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/me")
                .header(header::HOST, "127.0.0.1:8888")
                .header(header::AUTHORIZATION, "Bearer my-local-api-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let me = body_json(me).await;
    assert_eq!(me["authenticated"], true);
    assert_eq!(me["via"], "bearer");
    assert_eq!(me["user"]["name"], "api-token");

    // 错误 token 不放行
    let bad = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions")
                .header(header::HOST, "127.0.0.1:8888")
                .header(header::AUTHORIZATION, "Bearer wrong-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auto_mode_on_loopback_stays_password_free() {
    let harness = harness();
    let me = harness
        .app
        .clone()
        .oneshot(get("/api/auth/me"))
        .await
        .unwrap();
    let me = body_json(me).await;
    assert_eq!(me["auth_required"], false);
    assert_eq!(me["authenticated"], true);
    assert_eq!(me["via"], "local");
    assert_eq!(me["user"]["name"], "local");
    assert_eq!(me["needs_setup"], false);
}

// ================================================================ M4：问答通道与预算字段

#[tokio::test]
async fn questions_endpoints_and_session_budget_fields() {
    let harness = harness();

    let list = harness
        .app
        .clone()
        .oneshot(get("/api/questions"))
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    assert_eq!(
        body_json(list).await["questions"].as_array().unwrap().len(),
        0
    );

    let missing = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/questions/q_missing/answer",
            json!({ "answer": "A" }),
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(missing).await["error"]["code"], "E_NOT_FOUND");

    let empty = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/questions/q_missing/answer",
            json!({ "answer": "  " }),
        ))
        .await
        .unwrap();
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(empty).await["error"]["field"], "answer");

    // 新会话的详情带 spent_tokens / budget_tokens（聊天页预算条）
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "预算" }),
        ))
        .await
        .unwrap();
    let created = body_json(created).await;
    let id = created["session"]["id"].as_str().unwrap().to_string();
    let detail = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/sessions/{id}")))
        .await
        .unwrap();
    let detail = body_json(detail).await;
    assert_eq!(detail["session"]["spent_tokens"], 0);
    assert!(detail["session"]["budget_tokens"].as_u64().is_some());
    assert_eq!(detail["session"]["cwd_trusted"], false);
    assert_eq!(detail["session"]["has_project_config"], false);
}

#[tokio::test]
async fn change_password_rotates_hash_and_sessions() {
    let harness = login_harness(Some(SETUP_TOKEN), None);
    let cookie = do_setup(&harness).await;

    // 当前口令不对 → 401，口令不变
    let wrong = harness
        .app
        .clone()
        .oneshot(post_with_cookie(
            &harness,
            "/api/auth/password",
            json!({ "current_password": "wrong-password-1", "new_password": "brand-new-pass-2" }),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(wrong).await["error"]["code"], "E_BAD_CREDENTIALS");

    // 新口令太短 → 400
    let short = harness
        .app
        .clone()
        .oneshot(post_with_cookie(
            &harness,
            "/api/auth/password",
            json!({ "current_password": "correct-horse-1", "new_password": "short" }),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(short.status(), StatusCode::BAD_REQUEST);

    // 成功：返回新 cookie，旧 cookie 失效
    let changed = harness
        .app
        .clone()
        .oneshot(post_with_cookie(
            &harness,
            "/api/auth/password",
            json!({ "current_password": "correct-horse-1", "new_password": "brand-new-pass-2" }),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(changed.status(), StatusCode::OK);
    let new_cookie = cookie_of(&changed);
    assert!(new_cookie.starts_with("wc_session="), "{new_cookie}");

    let old = harness
        .app
        .clone()
        .oneshot(get_with_cookie("/api/sessions", &cookie))
        .await
        .unwrap();
    assert_eq!(
        old.status(),
        StatusCode::UNAUTHORIZED,
        "改口令后旧会话应失效"
    );

    let fresh = harness
        .app
        .clone()
        .oneshot(get_with_cookie("/api/sessions", &new_cookie))
        .await
        .unwrap();
    assert_eq!(fresh.status(), StatusCode::OK, "新 cookie 可用");

    // 旧口令登不上，新口令可以
    let old_login = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/auth/login",
            json!({ "username": "admin", "password": "correct-horse-1" }),
        ))
        .await
        .unwrap();
    assert_eq!(old_login.status(), StatusCode::UNAUTHORIZED);
    let new_login = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/auth/login",
            json!({ "username": "admin", "password": "brand-new-pass-2" }),
        ))
        .await
        .unwrap();
    assert_eq!(new_login.status(), StatusCode::OK);
}

// ================================================================ M5：记忆 L1–L3

#[tokio::test]
async fn memory_endpoints_round_trip() {
    let harness = harness();

    let list = harness
        .app
        .clone()
        .oneshot(get("/api/memory"))
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    assert_eq!(
        body_json(list).await["entries"].as_array().unwrap().len(),
        0
    );

    // 人工写一条长期记忆（直接 accepted）
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/memory",
            json!({ "text": "统一用 pnpm 安装依赖", "kind": "convention" }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = body_json(created).await;
    let entry = created["entry"].clone();
    let id = entry["id"].as_str().unwrap().to_string();
    assert_eq!(entry["scope"], "long_term");
    assert_eq!(entry["kind"], "convention");
    assert_eq!(entry["status"], "accepted");

    // 另一库同一句 → 409 并提示 move
    let conflict = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/memory",
            json!({ "text": "统一用 pnpm 安装依赖", "scope": "daily" }),
        ))
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let conflict = body_json(conflict).await;
    assert_eq!(conflict["error"]["code"], "E_CONFLICT");
    assert!(
        conflict["error"]["message"]
            .as_str()
            .unwrap()
            .contains("move"),
        "{conflict}"
    );

    // 关系 + 图
    let edge = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/memory/relate",
            json!({ "subject": "api", "predicate": "depends-on", "object": "db" }),
        ))
        .await
        .unwrap();
    assert_eq!(edge.status(), StatusCode::CREATED);
    let graph = harness
        .app
        .clone()
        .oneshot(get("/api/memory/graph"))
        .await
        .unwrap();
    let graph = body_json(graph).await;
    assert_eq!(graph["edges"].as_array().unwrap().len(), 1);
    assert_eq!(graph["edges"][0]["subject"], "api");
    assert!(graph["nodes"].as_array().unwrap().len() >= 2);

    // 空 subject → 400
    let bad = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/memory/relate",
            json!({ "subject": " ", "predicate": "p", "object": "o" }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(bad).await["error"]["field"], "subject");

    // 编辑长期条目 → 转回候选
    let edited = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/memory/{id}"),
            json!({ "text": "统一使用 pnpm" }),
        ))
        .await
        .unwrap();
    assert_eq!(edited.status(), StatusCode::OK);
    assert_eq!(body_json(edited).await["entry"]["status"], "candidate");

    // reject → accept
    let rejected = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/memory/{id}/reject"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::OK);
    assert_eq!(body_json(rejected).await["entry"]["status"], "rejected");
    let accepted = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/memory/{id}/accept"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(body_json(accepted).await["entry"]["status"], "accepted");

    // move 到 daily
    let moved = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/memory/{id}/move"),
            json!({ "scope": "daily" }),
        ))
        .await
        .unwrap();
    assert_eq!(moved.status(), StatusCode::OK);
    let moved = body_json(moved).await;
    assert_eq!(moved["entry"]["scope"], "daily");
    assert_eq!(moved["entry"]["status"], "accepted");

    // 过滤查询
    let filtered = harness
        .app
        .clone()
        .oneshot(get("/api/memory?scope=long_term&status=accepted"))
        .await
        .unwrap();
    let filtered = body_json(filtered).await;
    assert_eq!(
        filtered["entries"].as_array().unwrap().len(),
        1,
        "只剩关系那条"
    );

    // 删除 + 再操作 404
    let deleted = harness
        .app
        .clone()
        .oneshot(delete_req(&harness, &format!("/api/memory/{id}")))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    assert_eq!(body_json(deleted).await["deleted"], true);
    let missing = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/memory/{id}/accept"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

// ================================================================ M6：提示资源 / 附件 / 日志

fn write_file(path: &std::path::Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

#[tokio::test]
async fn skills_and_templates_respect_the_trust_gate() {
    let harness = harness();
    // 全局 skill + 模板
    write_file(
        &harness
            .state
            .paths
            .home
            .join("skills")
            .join("review")
            .join("SKILL.md"),
        "---\ndescription: 全局审查\n---\n全局正文",
    );
    write_file(
        &harness
            .state
            .paths
            .home
            .join("prompt-templates")
            .join("summarize.md"),
        "---\ndescription: 总结\n---\n总结 {args}",
    );
    // 项目目录 + 项目级 skill
    let project = harness.state.paths.home.join("proj-trust");
    write_file(
        &project
            .join(".wind-chalk")
            .join("skills")
            .join("proj-skill")
            .join("SKILL.md"),
        "---\ndescription: 项目技能\n---\n项目正文",
    );

    // 未信任：项目技能列出但 active=false
    let listed = harness
        .app
        .clone()
        .oneshot(get(&format!(
            "/api/skills?cwd={}",
            project.to_string_lossy().replace('\\', "%5C")
        )))
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let listed = body_json(listed).await;
    assert_eq!(listed["cwd_trusted"], false);
    let skills = listed["resources"].as_array().unwrap();
    let review = skills.iter().find(|item| item["name"] == "review").unwrap();
    assert_eq!(review["source"], "global");
    assert_eq!(review["active"], true);
    let proj = skills
        .iter()
        .find(|item| item["name"] == "proj-skill")
        .unwrap();
    assert_eq!(proj["source"], "project");
    assert_eq!(proj["trusted"], false);
    assert_eq!(proj["active"], false, "未信任的项目技能不得生效");

    // 模板列表
    let templates = harness
        .app
        .clone()
        .oneshot(get("/api/prompt-templates"))
        .await
        .unwrap();
    let templates = body_json(templates).await;
    assert_eq!(templates["resources"].as_array().unwrap().len(), 1);
    assert_eq!(templates["resources"][0]["name"], "summarize");

    // 信任项目目录
    let trusted = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/trust",
            json!({ "dir": project.to_string_lossy(), "approve": true }),
        ))
        .await
        .unwrap();
    assert_eq!(trusted.status(), StatusCode::OK);

    let listed = harness
        .app
        .clone()
        .oneshot(get(&format!(
            "/api/skills?cwd={}",
            project.to_string_lossy().replace('\\', "%5C")
        )))
        .await
        .unwrap();
    let listed = body_json(listed).await;
    assert_eq!(listed["cwd_trusted"], true);
    let proj = listed["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "proj-skill")
        .unwrap()
        .clone();
    assert_eq!(proj["trusted"], true);
    assert_eq!(proj["active"], true, "信任后项目技能生效");

    // 改项目技能内容 → 信任自动失效
    write_file(
        &project
            .join(".wind-chalk")
            .join("skills")
            .join("proj-skill")
            .join("SKILL.md"),
        "---\ndescription: 被改过\n---\n新正文",
    );
    let listed = harness
        .app
        .clone()
        .oneshot(get(&format!(
            "/api/skills?cwd={}",
            project.to_string_lossy().replace('\\', "%5C")
        )))
        .await
        .unwrap();
    let listed = body_json(listed).await;
    assert_eq!(listed["cwd_trusted"], false, "内容改动后旧信任失效");
    let proj = listed["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "proj-skill")
        .unwrap();
    assert_eq!(proj["active"], false);

    // 写/删：新增全局模板 + 非法名字 400 + 删除 200/404
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/prompt-templates",
            json!({ "name": "standup", "content": "---\ndescription: 站会报告\n---\n{args}" }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let bad = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/skills",
            json!({ "name": "../evil", "content": "x" }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let deleted = harness
        .app
        .clone()
        .oneshot(delete_req(&harness, "/api/prompt-templates/standup"))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let missing = harness
        .app
        .clone()
        .oneshot(delete_req(&harness, "/api/prompt-templates/standup"))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

fn upload_req(harness: &Harness, path: &str, mime: &str, bytes: Vec<u8>) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::HOST, "127.0.0.1:8888")
        .header(header::CONTENT_TYPE, mime)
        .header("x-wc-csrf", csrf(harness))
        .body(Body::from(bytes))
        .unwrap()
}

#[tokio::test]
async fn attachments_upload_placeholder_in_message_and_logs_tail() {
    let harness = harness();
    let base_url = start_mock_provider(concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"收到\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1},\"choices\":[]}\n\n",
        "data: [DONE]\n\n",
    ))
    .await;
    let profile = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "local-mock",
                "protocol": "openai",
                "preset": "llama_cpp",
                "base_url": base_url,
                "model": "mock-model",
                "context_window": 32768,
                "model_max_context": 32768,
                "caps": { "cache": "automatic" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(profile.status(), StatusCode::CREATED);
    let listed = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/model-profiles"))
            .await
            .unwrap(),
    )
    .await;
    let profile_id = listed["profiles"][0]["id"].as_i64().unwrap();
    harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/model-profiles/{profile_id}/activate"),
            json!({}),
        ))
        .await
        .unwrap();

    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "附件" }),
        ))
        .await
        .unwrap();
    let session_id = body_json(created).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 上传图片附件（原始字节体）
    let png = vec![0x89u8, 0x50, 0x4e, 0x47, 1, 2, 3, 4];
    let uploaded = harness
        .app
        .clone()
        .oneshot(upload_req(
            &harness,
            &format!("/api/sessions/{session_id}/attachments?name=shot.png&mime=image/png"),
            "image/png",
            png.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(uploaded.status(), StatusCode::CREATED);
    let uploaded = body_json(uploaded).await;
    let attachment_id = uploaded["attachment_id"].as_str().unwrap().to_string();
    assert_eq!(uploaded["mime"], "image/png");
    assert_eq!(uploaded["bytes"], png.len() as i64);
    assert_eq!(uploaded["sha256"].as_str().unwrap().len(), 64);
    assert!(
        harness
            .state
            .paths
            .files_dir
            .join(uploaded["sha256"].as_str().unwrap())
            .is_file(),
        "字节应写到 data/files/<sha256>"
    );

    // 不支持的 mime → 400
    let bad_mime = harness
        .app
        .clone()
        .oneshot(upload_req(
            &harness,
            &format!("/api/sessions/{session_id}/attachments?name=evil.exe"),
            "application/x-msdownload",
            vec![1, 2, 3],
        ))
        .await
        .unwrap();
    assert_eq!(bad_mime.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(bad_mime).await["error"]["field"], "mime");

    // 空文件 → 400
    let empty = harness
        .app
        .clone()
        .oneshot(upload_req(
            &harness,
            &format!("/api/sessions/{session_id}/attachments?name=empty.txt"),
            "text/plain",
            Vec::new(),
        ))
        .await
        .unwrap();
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);

    // 上传文本附件
    let text = harness
        .app
        .clone()
        .oneshot(upload_req(
            &harness,
            &format!("/api/sessions/{session_id}/attachments?name=notes.md"),
            "text/markdown",
            "# 设计\n关键约束：先写测试".as_bytes().to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(text.status(), StatusCode::CREATED);
    let text_id = body_json(text).await["attachment_id"]
        .as_str()
        .unwrap()
        .to_string();

    let list = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/sessions/{session_id}/attachments")))
        .await
        .unwrap();
    assert_eq!(
        body_json(list).await["attachments"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // 发消息带附件：图片变占位文本，文本附件嵌入正文
    let posted = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/messages"),
            json!({ "content": "看这两个附件", "attachments": [attachment_id, text_id] }),
        ))
        .await
        .unwrap();
    assert_eq!(
        posted.status(),
        StatusCode::CREATED,
        "{}",
        body_text(posted).await
    );

    // 消息正文里能看到占位符与文本附件
    let messages = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/sessions/{session_id}/messages")))
        .await
        .unwrap();
    let messages = body_json(messages).await;
    let user_text = messages["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        user_text.contains("[image: shot.png, 8 bytes]"),
        "图片应替为占位文本: {user_text}"
    );
    assert!(
        user_text.contains("关键约束：先写测试"),
        "文本附件应嵌入正文"
    );
    assert!(user_text.contains("[附件: notes.md"));

    // 附件也进证据库（evidence.kind = attachment）
    let evidence = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/sessions/{session_id}/evidence")))
        .await
        .unwrap();
    let evidence = body_json(evidence).await;
    let attachment_evidence = evidence["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["kind"] == "attachment")
        .count();
    assert_eq!(
        attachment_evidence, 2,
        "两个附件各写一条 attachment 证据: {evidence}"
    );

    // 附件原件可下载（/api/attachments/{id}/raw）
    let raw = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/attachments/{attachment_id}/raw")))
        .await
        .unwrap();
    assert_eq!(raw.status(), StatusCode::OK);
    assert_eq!(
        raw.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        raw.into_body().collect().await.unwrap().to_bytes().as_ref(),
        png.as_slice()
    );
    let raw_missing = harness
        .app
        .clone()
        .oneshot(get("/api/attachments/att_missing/raw"))
        .await
        .unwrap();
    assert_eq!(raw_missing.status(), StatusCode::NOT_FOUND);

    // 通道里有 attachment.placeholder 通知
    let mut saw_placeholder = false;
    for _ in 0..40 {
        let channel = harness
            .app
            .clone()
            .oneshot(get(&format!(
                "/api/sessions/{session_id}/channel?limit=200"
            )))
            .await
            .unwrap();
        let channel = body_json(channel).await;
        if channel["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["payload"]["code"] == "attachment.placeholder")
        {
            saw_placeholder = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(saw_placeholder, "应发 attachment.placeholder 通知");

    // 日志尾部（日志未初始化时返回空列表，但接口可用）
    let logs = harness
        .app
        .clone()
        .oneshot(get("/api/logs?tail=10"))
        .await
        .unwrap();
    assert_eq!(logs.status(), StatusCode::OK);
    let logs = body_json(logs).await;
    assert!(logs["lines"].is_array());
    assert_eq!(
        logs["lines"].as_array().unwrap().len(),
        0,
        "测试里没写日志文件"
    );
}

// ================================================================ M6 第二批：CLI-tool / MCP / 工具列表 / 通道检索

#[tokio::test]
async fn cli_tools_mcp_tools_and_channel_search_endpoints() {
    let harness = harness();

    // /api/tools：内置工具 + 空 CLI-tool
    let tools = harness
        .app
        .clone()
        .oneshot(get("/api/tools"))
        .await
        .unwrap();
    assert_eq!(tools.status(), StatusCode::OK);
    let tools = body_json(tools).await;
    assert!(
        tools["builtin"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "read")
    );
    assert_eq!(tools["cli_tools"].as_array().unwrap().len(), 0);
    assert!(tools["allow_risk"].as_str().is_some());

    // 写一条全局 CLI-tool
    let saved = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/cli-tools",
            json!({
                "name": "echo-tool",
                "command": "echo",
                "args": ["hello", "{{who}}"],
                "description": "打印问候",
                "risk": "low",
                "scope": "global"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        saved.status(),
        StatusCode::CREATED,
        "{}",
        body_text(saved).await
    );

    let listed = harness
        .app
        .clone()
        .oneshot(get("/api/cli-tools"))
        .await
        .unwrap();
    let listed = body_json(listed).await;
    let entry = &listed["tools"][0];
    assert_eq!(entry["name"], "echo-tool");
    assert_eq!(entry["source"], "global");
    assert_eq!(entry["active"], true);
    assert_eq!(entry["risk"], "low");

    // 与内置工具重名 → 400
    let bad = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/cli-tools",
            json!({ "name": "read", "command": "echo" }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    // 项目级 CLI-tool：未信任不生效，信任后生效
    let project = harness.state.paths.home.join("proj-cli");
    std::fs::create_dir_all(&project).unwrap();
    let project_saved = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/cli-tools",
            json!({
                "name": "proj-tool",
                "command": "echo",
                "args": ["p"],
                "scope": "project",
                "cwd": project.to_string_lossy()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        project_saved.status(),
        StatusCode::CREATED,
        "{}",
        body_text(project_saved).await
    );
    let listed = harness
        .app
        .clone()
        .oneshot(get(&format!(
            "/api/cli-tools?cwd={}",
            project.to_string_lossy().replace('\\', "%5C")
        )))
        .await
        .unwrap();
    let listed = body_json(listed).await;
    let proj_entry = listed["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "proj-tool")
        .unwrap();
    assert_eq!(proj_entry["trusted"], false);
    assert_eq!(proj_entry["active"], false);

    let trusted = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/trust",
            json!({ "dir": project.to_string_lossy(), "approve": true }),
        ))
        .await
        .unwrap();
    assert_eq!(trusted.status(), StatusCode::OK);
    let listed = harness
        .app
        .clone()
        .oneshot(get(&format!(
            "/api/cli-tools?cwd={}",
            project.to_string_lossy().replace('\\', "%5C")
        )))
        .await
        .unwrap();
    let listed = body_json(listed).await;
    let proj_entry = listed["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "proj-tool")
        .unwrap();
    assert_eq!(proj_entry["active"], true);

    // 删除 CLI-tool
    let deleted = harness
        .app
        .clone()
        .oneshot(delete_req(
            &harness,
            "/api/cli-tools/echo-tool?scope=global",
        ))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let missing = harness
        .app
        .clone()
        .oneshot(delete_req(
            &harness,
            "/api/cli-tools/echo-tool?scope=global",
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // MCP：项目配置未信任不生效，信任后生效；不启动 server
    std::fs::write(
        project.join(".wind-chalk").join("mcp.json"),
        r#"{"servers":[{"name":"fs","command":"npx","args":["-y","@mcp/fs"]}]}"#,
    )
    .unwrap();
    let mcp = harness
        .app
        .clone()
        .oneshot(get(&format!(
            "/api/mcp-servers?cwd={}",
            project.to_string_lossy().replace('\\', "%5C")
        )))
        .await
        .unwrap();
    let mcp = body_json(mcp).await;
    assert_eq!(mcp["started"], false);
    let server = mcp["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "fs")
        .unwrap();
    assert_eq!(server["trusted"], false, "改过 cli-tools.json 后旧信任失效");
    assert_eq!(server["active"], false);

    // 通道检索：缺 q → 400；正常查询返回空列表（没有运行就没有通道消息）
    let bad_search = harness
        .app
        .clone()
        .oneshot(get("/api/channel/search?q="))
        .await
        .unwrap();
    assert_eq!(bad_search.status(), StatusCode::BAD_REQUEST);
    let search = harness
        .app
        .clone()
        .oneshot(get("/api/channel/search?q=needle"))
        .await
        .unwrap();
    assert_eq!(search.status(), StatusCode::OK);
    assert_eq!(
        body_json(search).await["messages"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
async fn mcp_probe_reports_failures_and_lists_tools_when_available() {
    let harness = harness();
    let project = harness.state.paths.home.join("proj-mcp");
    std::fs::create_dir_all(project.join(".wind-chalk")).unwrap();
    std::fs::write(
        project.join(".wind-chalk").join("mcp.json"),
        r#"{"servers":[{"name":"broken","command":"definitely-not-a-real-binary-wc","risk":"low"}]}"#,
    )
    .unwrap();
    let trusted = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/trust",
            json!({ "dir": project.to_string_lossy(), "approve": true }),
        ))
        .await
        .unwrap();
    assert_eq!(trusted.status(), StatusCode::OK);

    let probed = harness
        .app
        .clone()
        .oneshot(get(&format!(
            "/api/mcp-servers?probe=true&cwd={}",
            project.to_string_lossy().replace('\\', "%5C")
        )))
        .await
        .unwrap();
    assert_eq!(probed.status(), StatusCode::OK);
    let probed = body_json(probed).await;
    assert_eq!(probed["probed"], true);
    let server = probed["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "broken")
        .unwrap();
    assert_eq!(server["active"], true);
    assert_eq!(server["risk"], "low");
    assert!(
        server["probe_error"]
            .as_str()
            .is_some_and(|text| text.contains("启动 MCP server")),
        "probe 失败应给出清晰的 probe_error: {server}"
    );
    assert_eq!(server["tools"].as_array().unwrap().len(), 0);

    // 不 probe 时没有 probe_error 字段
    let listed = harness
        .app
        .clone()
        .oneshot(get(&format!(
            "/api/mcp-servers?cwd={}",
            project.to_string_lossy().replace('\\', "%5C")
        )))
        .await
        .unwrap();
    let listed = body_json(listed).await;
    assert_eq!(listed["probed"], false);
    let server = listed["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "broken")
        .unwrap();
    assert!(server.get("probe_error").is_none());
}

#[tokio::test]
async fn embedded_web_assets_are_served_when_web_dir_is_missing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let web = dir.path().join("no-such-web");
    let paths = Paths::resolve(Some(dir.path()), Some(&web), &|_| None).unwrap();
    paths.ensure().unwrap();
    let db = Db::open(&paths.db_file).unwrap();
    db.run_sync(migrations::apply).unwrap();
    let store = Arc::new(SqliteStore::new(db));
    let bus = ChannelBus::new(8);
    let writer = ChannelWriter::spawn(store.clone(), bus.clone());
    let server = ResolvedServer {
        host: "127.0.0.1".into(),
        port: 8888,
        bind_addr: "127.0.0.1:8888".into(),
        allowed_hosts: vec![],
        auth_mode: AuthMode::Auto,
        port_source: Source::Default,
        host_source: Source::Default,
    };
    let state = Arc::new(AppState::new(
        server,
        paths,
        store,
        writer,
        bus,
        DeltaBus::new(8),
        SecretBox::new(&[7u8; 32]),
        derive_csrf_token_from_key(&[7u8; 32]),
    ));
    let app = router(state);
    let index = app.clone().oneshot(get("/")).await.unwrap();
    assert_eq!(index.status(), StatusCode::OK, "内嵌前端应兑底");
    let headers = index.headers().clone();
    let body = body_text(index).await;
    assert!(
        body.contains("wind-chalk") && body.contains("/js/main.js"),
        "{body}"
    );
    assert!(headers.get(header::CACHE_CONTROL).unwrap() == "no-cache");

    let js = app.clone().oneshot(get("/js/main.js")).await.unwrap();
    assert_eq!(js.status(), StatusCode::OK);
    let mime = js
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(mime.contains("javascript"), "{mime}");
    assert!(body_text(js).await.len() > 200);

    // 不存在的资源仍是 404 页面
    let missing = app.clone().oneshot(get("/nope.js")).await.unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

// ================================================================ M7 审查修复回归

#[tokio::test]
async fn m7_rules_validation_session_roles_catalog_tools_toggle_and_memory() {
    let harness = harness();

    // 1) 规则 JSON 写入前严格校验（不再静默 fail-closed）
    let bad_rules = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": { "tools.approval_rules": "not json" } }),
        ))
        .await
        .unwrap();
    assert_eq!(bad_rules.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(bad_rules).await["error"]["field"],
        "tools.approval_rules"
    );
    let bad_regex = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": { "tools.deny_rules": "[{\"id\":\"x\",\"rule\":{\"kind\":\"regex\",\"pattern\":\"([\"}}]" } }),
        ))
        .await
        .unwrap();
    assert_eq!(bad_regex.status(), StatusCode::BAD_REQUEST);
    let good_rules = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": {
                "tools.approval_rules": "[{\"id\":\"push\",\"rule\":{\"kind\":\"string\",\"pattern\":\"git push\"}}]",
                "tools.deny_rules": "[{\"id\":\"rm\",\"rule\":{\"kind\":\"regex\",\"pattern\":\"(?i)\\\\brm\\\\s+-rf\\\\s+/\"}}]"
            } }),
        ))
        .await
        .unwrap();
    assert_eq!(
        good_rules.status(),
        StatusCode::OK,
        "{}",
        body_text(good_rules).await
    );
    let bad_disabled = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": { "tools.disabled": "nope" } }),
        ))
        .await
        .unwrap();
    assert_eq!(bad_disabled.status(), StatusCode::BAD_REQUEST);

    // 2) 内置模型目录
    let catalog = harness
        .app
        .clone()
        .oneshot(get("/api/catalog/models"))
        .await
        .unwrap();
    assert_eq!(catalog.status(), StatusCode::OK);
    let catalog = body_json(catalog).await;
    assert!(!catalog["models"].as_array().unwrap().is_empty());
    assert_eq!(catalog["default_context_window"], 32000);

    // 3) 工具开关：PATCH /api/tools/{name}
    let disabled = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            "/api/tools/read",
            json!({ "enabled": false }),
        ))
        .await
        .unwrap();
    assert_eq!(disabled.status(), StatusCode::OK);
    let tools = harness
        .app
        .clone()
        .oneshot(get("/api/tools"))
        .await
        .unwrap();
    let tools = body_json(tools).await;
    let read = tools["builtin"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "read")
        .unwrap();
    assert_eq!(read["enabled"], false);
    let enabled = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            "/api/tools/read",
            json!({ "enabled": true }),
        ))
        .await
        .unwrap();
    assert_eq!(enabled.status(), StatusCode::OK);

    // 4) 会话级角色覆盖（PUT/GET /api/sessions/{id}/roles）
    for name in ["p1", "p2"] {
        let created = harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/model-profiles",
                json!({
                    "name": name,
                    "protocol": "openai",
                    "base_url": "https://api.example.com/v1",
                    "model": "mock",
                    "context_window": 32768,
                    "model_max_context": 32768,
                    "caps": { "cache": "automatic" }
                }),
            ))
            .await
            .unwrap();
        assert_eq!(
            created.status(),
            StatusCode::CREATED,
            "{}",
            body_text(created).await
        );
    }
    let session = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "覆盖" }),
        ))
        .await
        .unwrap();
    let session_id = body_json(session).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let bad_role = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            &format!("/api/sessions/{session_id}/roles"),
            json!({ "bindings": [{ "role": "wizard", "profile": "p2" }] }),
        ))
        .await
        .unwrap();
    assert_eq!(bad_role.status(), StatusCode::BAD_REQUEST);
    let bad_profile = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            &format!("/api/sessions/{session_id}/roles"),
            json!({ "bindings": [{ "role": "executor", "profile": "nope" }] }),
        ))
        .await
        .unwrap();
    assert_eq!(bad_profile.status(), StatusCode::BAD_REQUEST);
    let set = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            &format!("/api/sessions/{session_id}/roles"),
            json!({ "bindings": [{ "role": "executor", "profile": "p2" }] }),
        ))
        .await
        .unwrap();
    assert_eq!(set.status(), StatusCode::OK, "{}", body_text(set).await);
    let set = body_json(set).await;
    assert_eq!(set["overrides"][0]["profile"], "p2");
    // 传 null 清除覆盖
    let cleared = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            &format!("/api/sessions/{session_id}/roles"),
            json!({ "bindings": [{ "role": "executor", "profile": null }] }),
        ))
        .await
        .unwrap();
    let cleared = body_json(cleared).await;
    assert_eq!(cleared["overrides"].as_array().unwrap().len(), 0);

    // 5) 手动压缩：未绑定 compactor 角色 → 400
    let compact = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/compact"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(compact.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(compact).await["error"]["field"], "role");

    // 6) 记忆：daily 摘要自动补今天日期；搜索转义 LIKE 通配符；edit 可清空 entity
    let daily = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/memory",
            json!({ "text": "今日要点 100% 覆盖", "scope": "daily" }),
        ))
        .await
        .unwrap();
    assert_eq!(daily.status(), StatusCode::CREATED);
    let daily = body_json(daily).await;
    assert!(
        daily["entry"]["day"]
            .as_str()
            .is_some_and(|day| day.len() == 10),
        "{daily}"
    );
    let other = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/memory",
            json!({ "text": "今日要点 100x 覆盖", "scope": "daily" }),
        ))
        .await
        .unwrap();
    assert_eq!(other.status(), StatusCode::CREATED);
    let searched = harness
        .app
        .clone()
        .oneshot(get("/api/memory?q=100%25"))
        .await
        .unwrap();
    let searched = body_json(searched).await;
    assert_eq!(
        searched["entries"].as_array().unwrap().len(),
        1,
        "% 应当按字面匹配，不是通配符: {searched}"
    );
    let entry = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/memory",
            json!({ "text": "事实一条", "entity": "gateway" }),
        ))
        .await
        .unwrap();
    let entry_id = body_json(entry).await["entry"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let cleared_entity = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/memory/{entry_id}"),
            json!({ "entity": null }),
        ))
        .await
        .unwrap();
    assert_eq!(cleared_entity.status(), StatusCode::OK);
    assert!(
        body_json(cleared_entity).await["entry"]["entity"].is_null(),
        "显式 null 应能清空 entity"
    );

    // 7) 信任门相关：无效 cwd 不再静默当没传
    let bad_cwd = harness
        .app
        .clone()
        .oneshot(get("/api/skills?cwd=/definitely/not/a/dir"))
        .await
        .unwrap();
    assert_eq!(bad_cwd.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(bad_cwd).await["error"]["field"], "cwd");
}

// ================================================================ UI 反馈修复回归：工具策略 / 路径浏览 / CLI 探测 / 会话 cwd

#[tokio::test]
async fn tools_policy_fs_list_cli_probe_and_session_cwd() {
    let harness = harness();

    // 1) 工具卡片策略：审批等级 + 风险档覆盖
    let set_require = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            "/api/tools/read",
            json!({ "approval": "require" }),
        ))
        .await
        .unwrap();
    assert_eq!(set_require.status(), StatusCode::OK);
    assert_eq!(body_json(set_require).await["approval"], "require");
    let set_risk = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            "/api/tools/read",
            json!({ "risk": "high" }),
        ))
        .await
        .unwrap();
    assert_eq!(body_json(set_risk).await["policy_risk"], "high");
    let tools = harness
        .app
        .clone()
        .oneshot(get("/api/tools"))
        .await
        .unwrap();
    let tools = body_json(tools).await;
    let read = tools["builtin"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "read")
        .unwrap();
    assert_eq!(read["approval"], "require");
    assert_eq!(read["policy_risk"], "high");
    assert_eq!(read["effective_risk"], "high");
    // 非法审批等级 → 400
    let bad_approval = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            "/api/tools/read",
            json!({ "approval": "maybe" }),
        ))
        .await
        .unwrap();
    assert_eq!(bad_approval.status(), StatusCode::BAD_REQUEST);
    // 清除覆盖（risk=null + approval=inherit）
    let cleared = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            "/api/tools/read",
            json!({ "approval": "inherit", "risk": null }),
        ))
        .await
        .unwrap();
    let cleared = body_json(cleared).await;
    assert_eq!(cleared["approval"], "inherit");
    assert!(cleared["policy_risk"].is_null());

    // 2) 路径浏览：默认列主目录，不存在的目录 400
    let fs = harness
        .app
        .clone()
        .oneshot(get("/api/fs/list"))
        .await
        .unwrap();
    assert_eq!(fs.status(), StatusCode::OK);
    let fs = body_json(fs).await;
    assert!(fs["entries"].is_array());
    assert!(fs["path"].as_str().is_some());
    let fs_missing = harness
        .app
        .clone()
        .oneshot(get("/api/fs/list?path=/definitely/not/a/dir"))
        .await
        .unwrap();
    assert_eq!(fs_missing.status(), StatusCode::BAD_REQUEST);

    // 3) CLI 探测：跑 cargo --help 自动生成名字/描述/参数/风险
    let probe = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/cli-tools/probe",
            json!({ "command": "cargo" }),
        ))
        .await
        .unwrap();
    assert_eq!(probe.status(), StatusCode::OK, "{}", body_text(probe).await);
    let probe = body_json(probe).await;
    assert_eq!(probe["name"], "cargo");
    assert!(probe["params"]["properties"].is_object());
    assert!(probe["risk"].is_string());
    let probe_missing = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/cli-tools/probe",
            json!({ "command": "definitely-not-a-real-binary-wc" }),
        ))
        .await
        .unwrap();
    assert_eq!(probe_missing.status(), StatusCode::BAD_REQUEST);

    // 4) 会话工作目录：PATCH cwd / 清空 / 无效目录 400 / workspace.default_cwd
    let session = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "cwd" }),
        ))
        .await
        .unwrap();
    let session_id = body_json(session).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let workdir = harness.state.paths.home.join("proj-cwd");
    std::fs::create_dir_all(&workdir).unwrap();
    // 未绑定目录先试 PATCH → 400（会话目录只能选择已绑定工作空间）
    let unbound = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/sessions/{session_id}"),
            json!({ "cwd": workdir.to_string_lossy() }),
        ))
        .await
        .unwrap();
    assert_eq!(unbound.status(), StatusCode::BAD_REQUEST, "未绑定目录不能作为会话工作空间");
    let _workspace_id = bind_workspace_for_test(&harness, &workdir).await;
    let patched = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/sessions/{session_id}"),
            json!({ "cwd": workdir.to_string_lossy() }),
        ))
        .await
        .unwrap();
    assert_eq!(
        patched.status(),
        StatusCode::OK,
        "{}",
        body_text(patched).await
    );
    assert_eq!(
        body_json(patched).await["session"]["cwd"].as_str().unwrap(),
        wc_server::workspaces::normalize_dir_text(&workdir.to_string_lossy())
    );
    let bad_cwd = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/sessions/{session_id}"),
            json!({ "cwd": "/definitely/not/a/dir" }),
        ))
        .await
        .unwrap();
    assert_eq!(bad_cwd.status(), StatusCode::BAD_REQUEST);
    let cleared_cwd = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/sessions/{session_id}"),
            json!({ "cwd": "" }),
        ))
        .await
        .unwrap();
    assert!(body_json(cleared_cwd).await["session"]["cwd"].is_null());

    // workspace.default_cwd：新建会话自动带上默认工作目录
    let set_default = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": { "workspace.default_cwd": workdir.to_string_lossy() } }),
        ))
        .await
        .unwrap();
    assert_eq!(set_default.status(), StatusCode::OK);
    let auto = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "auto" }),
        ))
        .await
        .unwrap();
    assert_eq!(
        body_json(auto).await["session"]["cwd"].as_str().unwrap(),
        wc_server::workspaces::normalize_dir_text(&workdir.to_string_lossy())
    );

    // 5) health 暴露路径（数据库/主目录等）
    let health = harness
        .app
        .clone()
        .oneshot(get("/api/health"))
        .await
        .unwrap();
    let health = body_json(health).await;
    assert!(
        health["paths"]["db_file"]
            .as_str()
            .unwrap()
            .contains("wind-chalk.db")
    );
    assert!(health["paths"]["home"].is_string());
}

#[tokio::test]
async fn db_migrate_copies_snapshot_updates_config_and_pick_validates_kind() {
    let harness = harness();

    // 1) 系统对话框接口：非法 kind 直接 400（不会真的弹框）
    let bad_kind = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/fs/pick",
            json!({ "kind": "bogus" }),
        ))
        .await
        .unwrap();
    assert_eq!(bad_kind.status(), StatusCode::BAD_REQUEST);

    // 2) 模型思考链强度可保存 / 可清空
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "think-high",
                "protocol": "openai",
                "base_url": "https://api.example.com/v1",
                "model": "think-1",
                "thinking": "high",
                "caps": { "cache": "automatic" },
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        created.status(),
        StatusCode::CREATED,
        "{}",
        body_text(created).await
    );
    let created = body_json(created).await;
    assert_eq!(created["profile"]["thinking"], "high");
    let id = match &created["profile"]["id"] {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let cleared = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/model-profiles/{id}"),
            json!({
                "name": "think-high",
                "protocol": "openai",
                "base_url": "https://api.example.com/v1",
                "model": "think-1",
                "thinking": null,
                "caps": { "cache": "automatic" },
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        cleared.status(),
        StatusCode::OK,
        "{}",
        body_text(cleared).await
    );
    assert!(body_json(cleared).await["profile"]["thinking"].is_null());

    // 3) 数据库迁移：复制快照到新路径 + 写 config.json db_path
    let target = harness
        .state
        .paths
        .home
        .join("migrated")
        .join("wind-chalk-copy.db");
    let relative = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/db/migrate",
            json!({ "path": "relative/copy.db" }),
        ))
        .await
        .unwrap();
    assert_eq!(relative.status(), StatusCode::BAD_REQUEST);
    let migrated = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/db/migrate",
            json!({ "path": target.to_string_lossy() }),
        ))
        .await
        .unwrap();
    assert_eq!(
        migrated.status(),
        StatusCode::OK,
        "{}",
        body_text(migrated).await
    );
    let migrated = body_json(migrated).await;
    assert_eq!(migrated["path"], target.to_string_lossy().as_ref());
    assert_eq!(migrated["restart_required"], true);
    assert_eq!(migrated["config_updated"], true);
    assert!(migrated["bytes"].as_u64().unwrap() > 0);
    let bytes = std::fs::read(&target).expect("迁移产物存在");
    assert!(
        bytes.starts_with(b"SQLite format 3"),
        "迁移产物是合法 SQLite 文件"
    );
    let config: Value = serde_json::from_str(
        &std::fs::read_to_string(&harness.state.paths.config_file).expect("config.json 已写入"),
    )
    .unwrap();
    assert_eq!(config["db_path"], target.to_string_lossy().as_ref());
    // 目标已存在 → 400（不覆盖）
    let again = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/db/migrate",
            json!({ "path": target.to_string_lossy() }),
        ))
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::BAD_REQUEST);
    // 当前运行中的数据库路径不变（重启后才切换）
    let health = harness
        .app
        .clone()
        .oneshot(get("/api/health"))
        .await
        .unwrap();
    let health = body_json(health).await;
    assert_ne!(
        health["paths"]["db_file"],
        target.to_string_lossy().as_ref(),
        "运行中仍用旧库，新路径重启后生效"
    );
}

#[tokio::test]
async fn multi_model_activation_task_board_and_logs_work() {
    let harness = harness();

    // 1) 多模型同时激活：两个 profile 都激活，默认 = 最后激活的
    let mut ids = Vec::new();
    for name in ["model-a", "model-b"] {
        let created = harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/model-profiles",
                json!({
                    "name": name,
                    "protocol": "openai",
                    "base_url": "https://api.example.com/v1",
                    "model": name,
                    "caps": { "cache": "automatic" },
                }),
            ))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let created = body_json(created).await;
        ids.push(created["profile"]["id"].to_string());
    }
    for id in &ids {
        let activated = harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                &format!("/api/model-profiles/{id}/activate"),
                json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(activated.status(), StatusCode::OK);
    }
    let listed = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/model-profiles"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(listed["active_names"].as_array().unwrap().len(), 2);
    assert_eq!(listed["active"], "model-b");
    // 取消激活其中一个
    let deactivated = harness
        .app
        .clone()
        .oneshot(delete_req(
            &harness,
            &format!("/api/model-profiles/{}/activate", ids[1]),
        ))
        .await
        .unwrap();
    assert_eq!(deactivated.status(), StatusCode::OK);
    let deactivated = body_json(deactivated).await;
    assert_eq!(deactivated["active_names"], json!(["model-a"]));
    assert_eq!(deactivated["active"], "model-a");

    // 2) 任务白板：添加 → 下发 → 进行中 → 执行完成；情报共享；多智能体/工具可见
    let session = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "board" }),
        ))
        .await
        .unwrap();
    let session_id = body_json(session).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let created_task = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/tasks"),
            json!({
                "title": "实现登录接口",
                "acceptance": "cargo test 通过",
                "owner": "executor"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(created_task.status(), StatusCode::CREATED);
    let task = body_json(created_task).await["task"].clone();
    let task_id = task["id"].as_str().unwrap().to_string();
    assert_eq!(task["status"], "pending");
    for (status, extra) in [
        ("dispatched", json!({})),
        ("in_progress", json!({})),
        (
            "done",
            json!({ "result_summary": "登录接口已实现，测试通过", "review_note": "执行完成" }),
        ),
    ] {
        let mut body = extra;
        body["status"] = json!(status);
        let updated = harness
            .app
            .clone()
            .oneshot(patch_json(&harness, &format!("/api/tasks/{task_id}"), body))
            .await
            .unwrap();
        assert_eq!(updated.status(), StatusCode::OK, "PATCH task -> {status}");
        assert_eq!(body_json(updated).await["task"]["status"], status);
    }
    let finding = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/findings"),
            json!({ "kind": "risk", "content": "发现并发登录竞态" }),
        ))
        .await
        .unwrap();
    assert_eq!(finding.status(), StatusCode::CREATED);
    // 禁用 read 后，白板里执行器可见的工具列表也不应包含 read
    let disabled = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            "/api/tools/read",
            json!({ "enabled": false }),
        ))
        .await
        .unwrap();
    assert_eq!(disabled.status(), StatusCode::OK);
    let board = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/sessions/{session_id}/board")))
        .await
        .unwrap();
    assert_eq!(board.status(), StatusCode::OK);
    let board = body_json(board).await;
    assert_eq!(board["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(board["tasks"][0]["status"], "done");
    assert_eq!(
        board["tasks"][0]["result_summary"],
        "登录接口已实现，测试通过"
    );
    assert_eq!(board["findings"].as_array().unwrap().len(), 1);
    assert_eq!(board["stats"]["done"], 1);
    assert_eq!(board["agents"].as_array().unwrap().len(), 7);
    let executor_agent = board["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["role"] == "executor")
        .unwrap();
    assert_eq!(executor_agent["tasks"]["done"], 1);
    let tool_names: Vec<&str> = board["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(tool_names.contains(&"bash"), "可见工具应包含 bash");
    assert!(
        !tool_names.contains(&"read"),
        "被禁用的 read 不应出现在已启用工具列表"
    );
    // 重新启用 read 并删除任务 / 情报留档
    harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            "/api/tools/read",
            json!({ "enabled": true }),
        ))
        .await
        .unwrap();
    let removed = harness
        .app
        .clone()
        .oneshot(delete_req(&harness, &format!("/api/tasks/{task_id}")))
        .await
        .unwrap();
    assert_eq!(body_json(removed).await["deleted"], true);

    // 3) 日志可查看（/api/logs 返回尾部行）
    let logs = harness
        .app
        .clone()
        .oneshot(get("/api/logs?tail=20"))
        .await
        .unwrap();
    assert_eq!(logs.status(), StatusCode::OK);
    let logs = body_json(logs).await;
    assert!(logs["lines"].is_array());
    assert!(logs["path"].as_str().unwrap_or("").contains("wind-chalk"));
}
/// 与 `start_mock_sse` 相同，但记录每个请求体（用于断言 prompt 注入）。
async fn start_capture_mock_sse(
    body: String,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    let captured: std::sync::Arc<std::sync::Mutex<Vec<Value>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = captured.clone();
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(request): axum::Json<Value>| {
            let body = body.clone();
            let sink = sink.clone();
            async move {
                sink.lock().unwrap().push(request);
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/v1"), captured)
}

#[tokio::test]
async fn cli_tool_path_and_usage_are_loaded_on_demand() {
    let harness = harness();
    // planner 失败现在会终止 run；mock 统一返回一份合法单节点计划，使 planner 与 executor 均被真实调用。
    let plan_json = json!({
        "objective": "测试 CLI 上下文",
        "nodes": [{ "id": "T1", "title": "执行节点", "depends_on": [] }]
    })
    .to_string();
    let (base_url, captured) = start_capture_mock_sse(sse_text(&plan_json)).await;
    // 模型 profile
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "local-mock",
                "protocol": "openai",
                "preset": "llama_cpp",
                "base_url": base_url,
                "model": "mock-model",
                "context_window": 32768,
                "model_max_context": 32768,
                "caps": { "cache": "automatic" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let profile_id = body_json(created).await["profile"]["id"].to_string();
    let activated = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/model-profiles/{profile_id}/activate"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(activated.status(), StatusCode::OK);
    // 注册一个全局 CLI-tool（带路径、argv 模板、说明与参数 schema）
    let cli = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/cli-tools",
            json!({
                "name": "say-hi",
                "command": "node",
                "args": ["-e", "console.log('{{msg}}')"],
                "description": "用 node 打招呼",
                "risk": "low",
                "scope": "global",
                "params": { "type": "object", "properties": { "msg": { "type": "string" } } }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        cli.status(),
        StatusCode::CREATED,
        "{}",
        body_text(cli).await
    );
    // 会话 + 发消息触发运行（planner 兜底默认激活模型 → executor）
    let session = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "cli-ctx" }),
        ))
        .await
        .unwrap();
    let session_id = body_json(session).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    // 白板可见已启用 CLI-tool 的路径/参数模板/schema
    let board = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/board")))
            .await
            .unwrap(),
    )
    .await;
    let cli_entry = board["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "say-hi")
        .expect("白板工具列表包含已启用 CLI-tool");
    assert_eq!(cli_entry["source"], "cli");
    assert_eq!(cli_entry["command"], "node");
    assert_eq!(cli_entry["args"], json!(["-e", "console.log('{{msg}}')"]));
    assert_eq!(cli_entry["params"]["properties"]["msg"]["type"], "string");

    let posted = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/messages"),
            json!({ "content": "跟世界打个招呼" }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        posted.status(),
        StatusCode::CREATED | StatusCode::ACCEPTED
    ));
    poll_channel(&harness, &session_id, "done").await;

    let requests = captured.lock().unwrap().clone();
    assert!(!requests.is_empty(), "应收到模型请求");
    // CLI-tool 路径 / 参数模板改为按需取回，不再常驻 system prompt 与规划器上下文
    let executor_request = requests
        .iter()
        .find(|request| {
            request["messages"]
                .as_array()
                .and_then(|messages| messages.first())
                .and_then(|message| message["content"].as_str())
                .is_some_and(|content| content.contains("编码执行代理（executor）"))
        })
        .expect("应有一次 executor 请求");
    let executor_system = executor_request["messages"][0]["content"].as_str().unwrap();
    assert!(
        !executor_system.contains("console.log('{{msg}}')"),
        "CLI 用法不再常驻 system prompt：{executor_system}"
    );
    assert!(
        !executor_system.contains("已注册工具的使用说明"),
        "{executor_system}"
    );
    assert!(executor_system.contains("tool_list"), "{executor_system}");
    assert!(executor_system.contains("tool_call"), "{executor_system}");
    let tool_names: Vec<&str> = executor_request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert!(tool_names.contains(&"tool_list"));
    assert!(tool_names.contains(&"tool_call"));
    assert!(
        !tool_names.contains(&"say-hi"),
        "CLI-tool 的 schema 应延迟加载"
    );
    assert!(
        !tool_names.contains(&"http_fetch"),
        "安全工具的 schema 应延迟加载"
    );
    // 规划器只拿到常驻工具名 + 按需取回提示
    let planner_user = requests
        .iter()
        .filter_map(|request| request["messages"].as_array())
        .filter_map(|messages| messages.get(1))
        .filter_map(|message| message["content"].as_str())
        .find(|content| content.contains("可用工具及使用说明"))
        .expect("应有一次 planner 请求带工具上下文");
    assert!(
        !planner_user.contains("console.log('{{msg}}')"),
        "{planner_user}"
    );
    assert!(planner_user.contains("tool_list"), "{planner_user}");
}

fn sse_tool_call(id: &str, name: &str, arguments: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": arguments }
                    }]
                }
            }]
        }),
        serde_json::json!({ "choices": [{ "delta": {}, "finish_reason": "tool_calls" }] })
    )
}

fn first_evidence_id(text: &str) -> String {
    match text.find("ev_") {
        Some(pos) => text[pos..]
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
            .collect(),
        None => "ev_1".to_string(),
    }
}

#[tokio::test]
async fn board_auto_findings_memory_extraction_and_all_role_usage() {
    let harness = harness();
    // 这个用例验证父运行自身执行/验收/记忆抽取，关闭子代理避免 work 节点被自动派生
    let _ = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": { "subagents.enabled": false } }),
        ))
        .await;
    let captured: std::sync::Arc<std::sync::Mutex<Vec<Value>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let executor_calls = std::sync::Arc::new(std::sync::Mutex::new(0u32));
    let sink = captured.clone();
    let calls = executor_calls.clone();
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(request): axum::Json<Value>| {
            let sink = sink.clone();
            let calls = calls.clone();
            async move {
                sink.lock().unwrap().push(request.clone());
                let messages = request["messages"].as_array().cloned().unwrap_or_default();
                let system = messages
                    .first()
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("");
                let user = messages
                    .get(1)
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("");
                let body = if system.contains("任务规划器") {
                    sse_text(
                        r#"{"objective":"写 note.md 文档","analysis":"需要写入并汇报","nodes":[
                            {"id":"T1","title":"写入 note.md","depends_on":[]}
                        ]}"#,
                    )
                } else if system.contains("验收判定器") {
                    let evidence_id = first_evidence_id(user);
                    sse_text(&format!(
                        r#"{{"passed":true,"evidence_refs":["{evidence_id}"],"reason":"note.md 已写出"}}"#
                    ))
                } else if system.contains("经验抽取器") {
                    sse_text(
                        r#"{"long_term":[{"op":"add","text":"项目使用 SQLite 存任务白板","kind":"convention"}],
                            "session":{"goal":"写 note.md 文档","outcome":"已完成"},
                            "daily":{"highlights":["写入 note.md"]}}"#,
                    )
                } else {
                    let mut count = calls.lock().unwrap();
                    *count += 1;
                    if *count == 1 {
                        sse_tool_call(
                            "call_1",
                            "write",
                            r#"{"path":"note.md","content":"hello note"}"#,
                        )
                    } else {
                        sse_text("已写完 note.md，结论：任务完成")
                    }
                };
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base_url = format!("http://{addr}/v1");

    // profile（单模型，不显式绑定任何角色：planner/judge/memory 都走激活模型兜底）
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "local-mock",
                "protocol": "openai",
                "preset": "llama_cpp",
                "base_url": base_url,
                "model": "mock-model",
                "context_window": 32768,
                "model_max_context": 32768,
                "caps": { "cache": "automatic" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let profile_id = body_json(created).await["profile"]["id"].to_string();
    let activated = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/model-profiles/{profile_id}/activate"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(activated.status(), StatusCode::OK);

    // 会话 + 工作目录
    let workdir = harness.state.paths.home.join("auto-findings-work");
    std::fs::create_dir_all(&workdir).unwrap();
    let session = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "自动情报", "workspace_id": bind_workspace_for_test(&harness, &workdir).await }),
        ))
        .await
        .unwrap();
    let session_id = body_json(session).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let posted = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/messages"),
            json!({ "content": "帮我写 note.md 文档并验收" }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        posted.status(),
        StatusCode::CREATED | StatusCode::ACCEPTED
    ));
    poll_channel(&harness, &session_id, "done").await;

    // 1) 0.1.1 A6：关键情报共享只放事实/发现/风险/决策；过程流水走通道事件。
    let board = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/board")))
            .await
            .unwrap(),
    )
    .await;
    let findings = board["findings"].as_array().unwrap();
    let kinds: Vec<&str> = findings
        .iter()
        .filter_map(|finding| finding["kind"].as_str())
        .collect();
    for process_kind in [
        "result_summary",
        "document",
        "verification",
        "problem",
        "execution_error",
    ] {
        assert!(
            !kinds.contains(&process_kind),
            "过程流水 {process_kind} 不应进入关键情报共享，实际: {kinds:?}"
        );
    }
    // 过程流水在通道里可见（system.notice{code:board.event}）。
    let channel = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/channel/search?q=note.md"))
            .await
            .unwrap(),
    )
    .await;
    assert!(
        channel["messages"]
            .as_array()
            .is_some_and(|m| !m.is_empty()),
        "验收过程流水应能在通道检索到"
    );

    // 2) 记忆模块生效：memory 角色用激活模型兜底抽取并落库（长期候选）
    let memory = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/memory?scope=long_term"))
            .await
            .unwrap(),
    )
    .await;
    let entries = memory["entries"].as_array().unwrap();
    assert!(
        entries.iter().any(|entry| entry["text"]
            .as_str()
            .unwrap_or("")
            .contains("SQLite 存任务白板")),
        "记忆抽取应写入长期候选: {entries:?}"
    );

    // 3) 用量信息包含全部实际调用角色（planner / executor / judge / memory）
    let usage = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/usage"))
            .await
            .unwrap(),
    )
    .await;
    let roles: Vec<&str> = usage["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["role"].as_str())
        .collect();
    for role in ["planner", "executor", "memory"] {
        assert!(roles.contains(&role), "用量缺少角色 {role}: {roles:?}");
    }
}

#[tokio::test]
async fn board_failed_acceptance_records_problem_and_execution_error() {
    let harness = harness();
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(request): axum::Json<Value>| async move {
            let messages = request["messages"].as_array().cloned().unwrap_or_default();
            let system = messages
                .first()
                .and_then(|m| m["content"].as_str())
                .unwrap_or("");
            let body = if system.contains("任务规划器") {
                sse_text(
                    r#"{"objective":"缺失产物复核","analysis":"检查缺失文件","nodes":[
                        {"id":"T1","title":"执行步骤","depends_on":[]}
                    ]}"#,
                )
            } else {
                sse_text("已完成步骤 T1")
            };
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                body,
            )
                .into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "local-mock",
                "protocol": "openai",
                "preset": "llama_cpp",
                "base_url": format!("http://{addr}/v1"),
                "model": "mock-model",
                "context_window": 32768,
                "model_max_context": 32768,
                "caps": { "cache": "automatic" }
            }),
        ))
        .await
        .unwrap();
    let profile_id = body_json(created).await["profile"]["id"].to_string();
    harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/model-profiles/{profile_id}/activate"),
            json!({}),
        ))
        .await
        .unwrap();
    let session = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "失败情报" }),
        ))
        .await
        .unwrap();
    let session_id = body_json(session).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let posted = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/messages"),
            json!({ "content": "执行并检查缺失产物" }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        posted.status(),
        StatusCode::CREATED | StatusCode::ACCEPTED
    ));
    poll_channel(&harness, &session_id, "done").await;

    let board = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/board")))
            .await
            .unwrap(),
    )
    .await;
    let findings = board["findings"].as_array().unwrap();
    let kinds: Vec<&str> = findings
        .iter()
        .filter_map(|finding| finding["kind"].as_str())
        .collect();
    // 0.1.1 A6：失败路径的过程流水也只走通道，不进情报共享。
    for process_kind in [
        "result_summary",
        "verification",
        "problem",
        "execution_error",
    ] {
        assert!(
            !kinds.contains(&process_kind),
            "失败路径的过程流水 {process_kind} 不应进入情报共享，实际: {kinds:?}"
        );
    }
}

#[tokio::test]
async fn subagents_auto_plan_dispatch_and_manual_spawn_work() {
    let harness = harness();
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(request): axum::Json<Value>| async move {
            let messages = request["messages"].as_array().cloned().unwrap_or_default();
            let system = messages
                .first()
                .and_then(|message| message["content"].as_str())
                .unwrap_or("");
            let user = messages
                .iter()
                .rev()
                .find(|message| message["role"] == "user")
                .and_then(|message| message["content"].as_str())
                .unwrap_or("");
            let reply = if system.contains("任务规划器") {
                r#"{"objective":"并行执行两个任务","analysis":"相互独立可并行","nodes":[
                    {"id":"T1","title":"并行任务一","depends_on":[]},
                    {"id":"T2","title":"并行任务二","depends_on":[]}
                ]}"#
            } else if system.contains("[子代理模式]") {
                if user.contains("T1") || user.contains("并行任务一") {
                    "T1 已完成：alpha 结论"
                } else if user.contains("T2") || user.contains("并行任务二") {
                    "T2 已完成：beta 结论"
                } else if user.contains("手动子代理") {
                    "手动子代理完成：gamma 结论"
                } else {
                    "子代理已完成"
                }
            } else if user.contains("手动子代理") {
                "父代理收到手动子代理结果"
            } else {
                "完成"
            };
            let body = sse_text(reply);
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                body,
            )
                .into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "local-mock",
                "protocol": "openai",
                "preset": "llama_cpp",
                "base_url": format!("http://{addr}/v1"),
                "model": "mock-model",
                "context_window": 32768,
                "model_max_context": 32768,
                "caps": { "cache": "automatic" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let profile_id = body_json(created).await["profile"]["id"].to_string();
    harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/model-profiles/{profile_id}/activate"),
            json!({}),
        ))
        .await
        .unwrap();

    // 1) subagents.auto：planner 计划的两个并行 work 节点自动派发为子代理并发执行
    let session = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "子代理并发" }),
        ))
        .await
        .unwrap();
    let session_id = body_json(session).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let posted = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/messages"),
            json!({ "content": "并行完成两个任务" }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        posted.status(),
        StatusCode::CREATED | StatusCode::ACCEPTED
    ));
    poll_channel(&harness, &session_id, "done").await;

    let board = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/board")))
            .await
            .unwrap(),
    )
    .await;
    let tasks = board["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2, "计划 2 个节点都应落到白板: {tasks:?}");
    assert!(
        tasks.iter().all(|task| task["status"] == "done"),
        "两个节点最终都应执行完成: {tasks:?}"
    );
    let subagents = board["subagents"].as_array().unwrap();
    assert_eq!(
        subagents.len(),
        2,
        "T1/T2 应各派生一个子代理: {subagents:?}"
    );
    assert!(
        subagents.iter().all(|sub| sub["status"] == "done"),
        "{subagents:?}"
    );
    let summaries: Vec<&str> = subagents
        .iter()
        .filter_map(|sub| sub["result_summary"].as_str())
        .collect();
    assert!(
        summaries.iter().any(|text| text.contains("alpha"))
            && summaries.iter().any(|text| text.contains("beta")),
        "子代理结果概要应来自子会话最终回复: {summaries:?}"
    );
    // 0.1.1 A6：子代理结果概要只走 subagent.finished 通道事件，不进情报共享。
    let findings = board["findings"].as_array().unwrap();
    assert!(
        !findings
            .iter()
            .any(|finding| finding["kind"] == "result_summary"),
        "过程流水不应进入情报共享: {findings:?}"
    );
    // 父通道记录了子代理生命周期事件
    let channel = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!(
                "/api/sessions/{session_id}/channel?limit=200"
            )))
            .await
            .unwrap(),
    )
    .await;
    let kinds: Vec<&str> = channel["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"subagent.spawned"), "{kinds:?}");
    assert!(kinds.contains(&"subagent.finished"), "{kinds:?}");
    // 子会话不出现在会话列表里
    let listed = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/sessions?limit=100"))
            .await
            .unwrap(),
    )
    .await;
    let listed_ids: Vec<&str> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert!(listed_ids.contains(&session_id.as_str()));
    for sub in subagents {
        let child = sub["child_session_id"].as_str().unwrap();
        assert!(!listed_ids.contains(&child), "子会话不应混入会话列表");
        // 详情 + 过程检索
        let detail = body_json(
            harness
                .app
                .clone()
                .oneshot(get(&format!(
                    "/api/subagents/{}",
                    sub["id"].as_str().unwrap()
                )))
                .await
                .unwrap(),
        )
        .await;
        assert!(!detail["messages"].as_array().unwrap().is_empty());
    }
    let traces = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!(
                "/api/sessions/{session_id}/subagents/traces?q=alpha"
            )))
            .await
            .unwrap(),
    )
    .await;
    assert!(
        !traces["matches"].as_array().unwrap().is_empty(),
        "应能跨子代理检索过程"
    );

    // 2) 人工派生子代理（POST /api/sessions/{id}/subagents）
    let manual = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/subagents"),
            json!({
                "title": "手动任务",
                "instruction": "请完成手动子代理任务",
                "role": "executor"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        manual.status(),
        StatusCode::CREATED,
        "{}",
        body_text(manual).await
    );
    let manual = body_json(manual).await;
    let manual_id = manual["subagent"]["id"].as_str().unwrap().to_string();
    // 轮询到 done
    for _ in 0..100 {
        let detail = body_json(
            harness
                .app
                .clone()
                .oneshot(get(&format!("/api/subagents/{manual_id}")))
                .await
                .unwrap(),
        )
        .await;
        if detail["subagent"]["status"] == "done" {
            assert!(
                detail["subagent"]["result_summary"]
                    .as_str()
                    .unwrap_or("")
                    .contains("gamma")
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let detail = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/subagents/{manual_id}")))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        detail["subagent"]["status"], "done",
        "手动子代理应完成: {detail:?}"
    );

    // 3) 深度上限：max_depth=0 时拒绝派生子代理
    let set_depth = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": { "subagents.max_depth": 0 } }),
        ))
        .await
        .unwrap();
    assert_eq!(
        set_depth.status(),
        StatusCode::OK,
        "{}",
        body_text(set_depth).await
    );
    let rejected = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/subagents"),
            json!({ "title": "不允许", "instruction": "深度为 0 时不能派生" }),
        ))
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
}

// ---------------------------------------------------------------- 通知渠道 / 自定义工具 / 模型记录

#[tokio::test]
async fn notify_channels_crud_and_test_delivery() {
    let harness = harness();
    let _ = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": { "notify.allow_private_urls": true } }),
        ))
        .await;
    // 本地最小 HTTP 服务：收一次请求并返回飞书/钉钉风格的 {"code":0}
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let body = r#"{"code":0}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });

    // 校验：非法类型 / 事件被拒
    let bad = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/notify/channels",
            json!({ "name": "bad", "kind": "sms", "url": "https://example.com" }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let bad = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/notify/channels",
            json!({ "name": "bad", "kind": "webhook", "url": "https://example.com", "events": ["nope"] }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/notify/channels",
            json!({
                "name": "本地测试群",
                "kind": "webhook",
                "url": format!("http://{addr}/hook"),
                "secret": "s3cret",
                "events": ["run.completed"],
                "enabled": true
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        created.status(),
        StatusCode::CREATED,
        "{}",
        body_text(created).await
    );
    let created = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/notify/channels",
                json!({
                    "name": "本地测试群2",
                    "kind": "webhook",
                    "url": format!("http://{addr}/hook"),
                    "events": []
                }),
            ))
            .await
            .unwrap(),
    )
    .await;

    let listed = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/notify/channels"))
            .await
            .unwrap(),
    )
    .await;
    let channels = listed["channels"].as_array().unwrap();
    assert!(
        channels
            .iter()
            .any(|item| item["name"] == "本地测试群" && item["has_secret"] == true)
    );
    assert!(channels.iter().all(|item| item.get("secret").is_none()));
    assert!(
        listed["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e == "approval.pending")
    );

    // 更新启用状态
    let channel_id = channels
        .iter()
        .find(|item| item["name"] == "本地测试群")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let patched = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/notify/channels/{channel_id}"),
            json!({ "enabled": false }),
        ))
        .await
        .unwrap();
    assert_eq!(patched.status(), StatusCode::OK);
    assert_eq!(body_json(patched).await["enabled"], false);

    // 测试发送（即使渠道被停用也允许手工测试）
    let tested = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/notify/channels/{channel_id}/test"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(
        tested.status(),
        StatusCode::OK,
        "{}",
        body_text(tested).await
    );
    let tested = body_json(tested).await;
    assert_eq!(tested["ok"], true, "{tested}");
    assert_eq!(tested["status_code"], 200);
    server.join().unwrap();

    let deliveries = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/notify/deliveries"))
            .await
            .unwrap(),
    )
    .await;
    let rows = deliveries["deliveries"].as_array().unwrap();
    assert!(
        rows.iter().any(|row| row["event"] == "test"
            && row["ok"] == true
            && row["channel_name"] == "本地测试群"),
        "{deliveries}"
    );

    // 删除后不存在
    let deleted = harness
        .app
        .clone()
        .oneshot(delete_req(
            &harness,
            &format!("/api/notify/channels/{channel_id}"),
        ))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let missing = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/notify/channels/{channel_id}/test"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let _ = created;
}

#[tokio::test]
async fn custom_tools_crud_scripts_and_project_trust_gate() {
    let harness = harness();

    // 校验：非法 URL / 与内置重名
    let bad = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/custom-tools",
            json!({ "name": "weather", "kind": "http", "url": "ftp://example.com" }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let bad = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/custom-tools",
            json!({ "name": "read", "kind": "http", "url": "https://example.com" }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    let saved = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/custom-tools",
            json!({
                "name": "weather",
                "kind": "http",
                "method": "GET",
                "url": "https://example.com/api?q={{city}}",
                "description": "查天气",
                "risk": "low",
                "params": {
                    "type": "object",
                    "properties": { "city": { "type": "string" } },
                    "required": ["city"]
                }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        saved.status(),
        StatusCode::CREATED,
        "{}",
        body_text(saved).await
    );

    let saved = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/custom-tools",
            json!({
                "name": "demo-script",
                "kind": "script",
                "runtime": "node",
                "code": "console.log(process.env.WC_TOOL_ARGS || '{}');",
                "description": "演示脚本",
                "risk": "medium"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        saved.status(),
        StatusCode::CREATED,
        "{}",
        body_text(saved).await
    );
    let script_path = harness
        .state
        .paths
        .home
        .join("scripts")
        .join("demo-script.js");
    assert!(script_path.is_file(), "脚本文件应写到 scripts/ 下");

    let listed = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/custom-tools"))
            .await
            .unwrap(),
    )
    .await;
    let tools = listed["tools"].as_array().unwrap();
    let weather = tools.iter().find(|t| t["name"] == "weather").unwrap();
    assert_eq!(weather["kind"], "http");
    assert_eq!(weather["method"], "GET");
    assert_eq!(weather["url"], "https://example.com/api?q={{city}}");
    let script = tools.iter().find(|t| t["name"] == "demo-script").unwrap();
    assert_eq!(script["runtime"], "node");
    assert!(
        script["code"]
            .as_str()
            .is_some_and(|code| code.contains("WC_TOOL_ARGS"))
    );

    // /api/tools 里应显示为已注册的 custom 工具
    let tools_page = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/tools"))
            .await
            .unwrap(),
    )
    .await;
    let custom = tools_page["custom_tools"].as_array().unwrap();
    let weather = custom.iter().find(|t| t["name"] == "weather").unwrap();
    assert_eq!(weather["registered"], true);
    assert_eq!(weather["effective_risk"], "low");

    // 项目级：未信任时列出但不生效
    let project = tempfile::tempdir().unwrap();
    let project_cwd = project.path().to_string_lossy().to_string();
    let saved = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/custom-tools",
            json!({
                "name": "proj-tool",
                "kind": "http",
                "url": "https://example.com/project",
                "scope": "project",
                "cwd": project_cwd
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        saved.status(),
        StatusCode::CREATED,
        "{}",
        body_text(saved).await
    );
    assert!(
        project
            .path()
            .join(".wind-chalk")
            .join("custom-tools.json")
            .is_file()
    );
    let listed = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/custom-tools?cwd={project_cwd}")))
            .await
            .unwrap(),
    )
    .await;
    let proj = listed["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "proj-tool")
        .unwrap();
    assert_eq!(proj["source"], "project");
    assert_eq!(proj["active"], false, "未信任的项目级工具不应生效");
    assert_eq!(proj["registered"], Value::Null);

    // 路径穿越的工具名必须在落盘前被拒（不能写出 scripts/ 目录之外的文件）
    let traversal = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/custom-tools",
            json!({
                "name": "../evil",
                "kind": "script",
                "runtime": "node",
                "code": "console.log('evil');"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(traversal.status(), StatusCode::BAD_REQUEST);
    assert!(
        !harness.state.paths.home.join("evil.js").exists(),
        "非法工具名不应写出 scripts/ 目录之外的文件"
    );

    // 脚本更新为 HTTP 工具时，旧脚本文件应被清理
    let converted_script = harness
        .state
        .paths
        .home
        .join("scripts")
        .join("convert-me.js");
    let saved = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/custom-tools",
            json!({
                "name": "convert-me",
                "kind": "script",
                "runtime": "node",
                "code": "console.log('convert');"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::CREATED);
    assert!(converted_script.is_file());
    let saved = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/custom-tools",
            json!({
                "name": "convert-me",
                "kind": "http",
                "url": "https://example.com/convert"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        saved.status(),
        StatusCode::CREATED,
        "{}",
        body_text(saved).await
    );
    assert!(
        !converted_script.exists(),
        "转换为 HTTP 工具后旧脚本文件应被清理"
    );
    let deleted = harness
        .app
        .clone()
        .oneshot(delete_req(&harness, "/api/custom-tools/convert-me"))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);

    // 删除全局工具（脚本及其文件一并清理）
    for name in ["weather", "demo-script"] {
        let deleted = harness
            .app
            .clone()
            .oneshot(delete_req(&harness, &format!("/api/custom-tools/{name}")))
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::OK);
    }
    assert!(!script_path.exists(), "删除工具后脚本文件应清理");
    let missing = harness
        .app
        .clone()
        .oneshot(delete_req(&harness, "/api/custom-tools/weather"))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn llm_records_capture_filter_detail_and_clear() {
    let harness = harness();
    disable_planning(&harness).await;
    let base_url = start_mock_provider(concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello \"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"world\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":2},\"choices\":[]}\n\n",
        "data: [DONE]\n\n",
    ))
    .await;

    let profile = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "local-mock",
                "protocol": "openai",
                "preset": "llama_cpp",
                "base_url": base_url,
                "model": "mock-model",
                "context_window": 32768,
                "model_max_context": 32768,
                "caps": { "cache": "automatic" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        profile.status(),
        StatusCode::CREATED,
        "{}",
        body_text(profile).await
    );
    let listed = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/model-profiles"))
            .await
            .unwrap(),
    )
    .await;
    let id = listed["profiles"][0]["id"].as_i64().unwrap();
    harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/model-profiles/{id}/activate"),
            json!({}),
        ))
        .await
        .unwrap();

    let workdir = harness.state.paths.home.join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "llm-record", "workspace_id": bind_workspace_for_test(&harness, &workdir).await }),
        ))
        .await
        .unwrap();
    let session_id = body_json(created).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let posted = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/messages"),
            json!({ "content": "say hello" }),
        ))
        .await
        .unwrap();
    assert_eq!(
        posted.status(),
        StatusCode::CREATED,
        "{}",
        body_text(posted).await
    );
    poll_channel(&harness, &session_id, "done").await;

    // 记录是异步落库的，轮询等待
    let mut records = Vec::new();
    for _ in 0..60 {
        let payload = body_json(
            harness
                .app
                .clone()
                .oneshot(get(&format!("/api/llm-records?session_id={session_id}")))
                .await
                .unwrap(),
        )
        .await;
        records = payload["records"].as_array().cloned().unwrap_or_default();
        if !records.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!records.is_empty(), "运行后应产生模型记录");
    let first = records
        .iter()
        .find(|record| record["role"] == "executor")
        .expect("应有 executor 记录");
    assert_eq!(first["status"], "ok", "{first}");
    assert_eq!(first["model"], "mock-model");
    assert_eq!(first["profile"], "local-mock");
    assert_eq!(first["input_tokens"], 12);
    assert_eq!(first["output_tokens"], 2);
    assert_eq!(first["session_id"], session_id);
    assert!(
        first["run_id"].as_str().is_some_and(|run| !run.is_empty()),
        "{first}"
    );
    assert!(
        first["response_preview"]
            .as_str()
            .is_some_and(|text| text.contains("hello world")),
        "{first}"
    );
    let record_id = first["id"].as_i64().unwrap();

    // 角色过滤
    let only_executor = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!(
                "/api/llm-records?session_id={session_id}&role=executor"
            )))
            .await
            .unwrap(),
    )
    .await;
    assert!(!only_executor["records"].as_array().unwrap().is_empty());
    let no_judge = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!(
                "/api/llm-records?session_id={session_id}&role=judge"
            )))
            .await
            .unwrap(),
    )
    .await;
    assert!(no_judge["records"].as_array().unwrap().is_empty());

    // 详情
    let detail = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/llm-records/{record_id}")))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(detail["role"], "executor");
    assert!(
        detail["request"]["messages"]
            .as_array()
            .is_some_and(|messages| !messages.is_empty()),
        "{detail}"
    );
    assert_eq!(detail["response_text"], "hello world");
    assert_eq!(detail["tool_calls"], json!([]));

    // 清空
    let cleared = body_json(
        harness
            .app
            .clone()
            .oneshot(delete_req(
                &harness,
                &format!("/api/llm-records?session_id={session_id}"),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert!(cleared["deleted"].as_u64().unwrap() >= 1, "{cleared}");
    let after = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/llm-records?session_id={session_id}")))
            .await
            .unwrap(),
    )
    .await;
    assert!(after["records"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn custom_http_tool_executes_with_template_substitution() {
    use wc_tools::{CustomToolSpec, HttpTool, Tool, ToolContext};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(std::sync::Mutex::new(String::new()));
    let captured_clone = captured.clone();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        if let Ok((mut stream, _)) = listener.accept() {
            let mut raw = Vec::new();
            let mut buffer = [0u8; 2048];
            loop {
                let read = stream.read(&mut buffer).unwrap_or(0);
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&buffer[..read]);
                if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let headers_end = raw
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|index| index + 4)
                .unwrap_or(raw.len());
            let header_text = String::from_utf8_lossy(&raw[..headers_end]).to_string();
            let content_length = header_text
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|value| value.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while raw.len() < headers_end + content_length {
                let read = stream.read(&mut buffer).unwrap_or(0);
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&buffer[..read]);
            }
            *captured_clone.lock().unwrap() = String::from_utf8_lossy(&raw).to_string();
            let body = r#"{"ok":true,"temp":21}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });

    let mut headers = std::collections::BTreeMap::new();
    headers.insert("x-from".to_string(), "wc".to_string());
    let spec = CustomToolSpec::Http {
        name: "weather".to_string(),
        description: Some("查天气".to_string()),
        method: Some("POST".to_string()),
        url: format!("http://{addr}/api?city={{{{city}}}}"),
        headers,
        body: Some("{\"q\":\"{{city}}\"}".to_string()),
        risk: Some("low".to_string()),
        params: Some(json!({
            "type": "object",
            "properties": { "city": { "type": "string" } },
            "required": ["city"]
        })),
        enabled: Some(true),
        timeout_seconds: Some(5),
    };
    let tool = HttpTool::from_spec(spec);
    let workdir = std::env::temp_dir();
    let ctx = ToolContext::new(&workdir);
    let outcome = tool.call(&ctx, json!({ "city": "北京" })).await;
    assert!(outcome.error_code.is_none(), "{}", outcome.output);
    assert!(outcome.output.contains("HTTP 200"), "{}", outcome.output);
    assert!(outcome.output.contains("\"temp\":21"), "{}", outcome.output);
    server.join().unwrap();
    let request = captured.lock().unwrap().clone();
    assert!(
        request.starts_with("POST /api?city=%E5%8C%97%E4%BA%AC "),
        "{request}"
    );
    assert!(
        request.to_ascii_lowercase().contains("x-from: wc"),
        "{request}"
    );
    assert!(request.contains("{\"q\":\"北京\"}"), "{request}");

    // 缺少必填参数
    let outcome = tool.call(&ctx, json!({})).await;
    assert_eq!(outcome.error_code, Some(wc_core::ErrorCode::ToolArgs));
}

#[tokio::test]
async fn custom_script_tool_passes_args_via_env() {
    use wc_tools::{CustomToolSpec, ScriptTool, Tool, ToolContext};
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        return; // 环境没有 node 时跳过执行测试
    }
    let dir = tempfile::tempdir().unwrap();
    let script_path = dir.path().join("echo.js");
    std::fs::write(
        &script_path,
        "const args = JSON.parse(process.env.WC_TOOL_ARGS || '{}'); console.log('got:' + args.name);",
    )
    .unwrap();
    let spec = CustomToolSpec::Script {
        name: "echo-script".to_string(),
        description: Some("回显参数".to_string()),
        runtime: "node".to_string(),
        file: "echo.js".to_string(),
        risk: Some("low".to_string()),
        params: Some(json!({
            "type": "object",
            "properties": { "name": { "type": "string" } },
            "required": ["name"]
        })),
        enabled: Some(true),
        timeout_seconds: Some(10),
    };
    let tool = ScriptTool::new(spec, script_path);
    let ctx = ToolContext::new(dir.path());
    let outcome = tool.call(&ctx, json!({ "name": "wind" })).await;
    assert!(outcome.error_code.is_none(), "{}", outcome.output);
    assert!(outcome.output.contains("got:wind"), "{}", outcome.output);
}

#[tokio::test]
async fn notify_dispatch_filters_events_and_records_delivery() {
    let harness = harness();
    let _ = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": { "notify.allow_private_urls": true } }),
        ))
        .await;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0u8; 8192];
            let _ = stream.read(&mut buffer);
            let body = r#"{"ok":true}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    // 订阅 run.completed 的本地渠道
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/notify/channels",
            json!({
                "name": "dispatch-test",
                "kind": "webhook",
                "url": format!("http://{addr}/hook"),
                "events": ["run.completed"]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    // 订阅其它事件且不可达的渠道不应被触发（事件过滤）
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/notify/channels",
            json!({
                "name": "other-event",
                "kind": "webhook",
                "url": "http://127.0.0.1:1/never",
                "events": ["run.failed"]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);

    wc_server::notify::dispatch(
        &harness.state,
        "run.completed",
        json!({ "session_id": "s_test", "run_id": "r_test", "status": "completed", "turns": 1 }),
    )
    .await;
    server.join().unwrap();

    let deliveries = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/notify/deliveries"))
            .await
            .unwrap(),
    )
    .await;
    let rows = deliveries["deliveries"].as_array().unwrap();
    assert!(
        rows.iter().any(|row| row["event"] == "run.completed"
            && row["channel_name"] == "dispatch-test"
            && row["ok"] == true),
        "{deliveries}"
    );
    assert!(
        !rows.iter().any(|row| row["channel_name"] == "other-event"),
        "未订阅的事件不应投递: {deliveries}"
    );
}

#[tokio::test]
async fn finding_verification_poe_history_retest_and_session_scope() {
    let harness = harness();
    let workdir = harness.state.paths.home.join("work-scope");
    std::fs::create_dir_all(&workdir).unwrap();
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "finding-test", "workspace_id": bind_workspace_for_test(&harness, &workdir).await }),
        ))
        .await
        .unwrap();
    let session_id = body_json(created).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/findings"),
            json!({ "kind": "risk", "content": "登录接口存在并发竞态" }),
        ))
        .await
        .unwrap();
    assert_eq!(
        created.status(),
        StatusCode::CREATED,
        "{}",
        body_text(created).await
    );
    let finding_id = body_json(created).await["finding"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 非法状态
    let bad = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/findings/{finding_id}/verification"),
            json!({ "status": "nonsense" }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    // verified 需要说明或证据
    let bad = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/findings/{finding_id}/verification"),
            json!({ "status": "verified", "poe_level": "exploit" }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    // 标记验证 + POE + 合法证据（P1-1：evidence_ids 必须存在于本会话）
    let evidence_dir = harness.state.paths.evidence_dir.clone();
    std::fs::create_dir_all(&evidence_dir).unwrap();
    let ev1 = harness
        .state
        .store
        .write_evidence(
            &evidence_dir,
            wc_store::NewEvidence {
                node_key: None,
                session_id: session_id.clone(),
                run_id: None,
                tool_call_id: None,
                kind: "tool_output".into(),
                bytes: b"repro 1".to_vec(),
                mime: Some("text/plain".into()),
                meta_json: None,
            },
        )
        .await
        .unwrap();
    let ev2 = harness
        .state
        .store
        .write_evidence(
            &evidence_dir,
            wc_store::NewEvidence {
                node_key: None,
                session_id: session_id.clone(),
                run_id: None,
                tool_call_id: None,
                kind: "tool_output".into(),
                bytes: b"repro 2".to_vec(),
                mime: Some("text/plain".into()),
                meta_json: None,
            },
        )
        .await
        .unwrap();
    let verified = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/findings/{finding_id}/verification"),
            json!({
                "status": "verified",
                "poe_level": "exploit",
                "note": "已在测试环境复现 3 次",
                "evidence_ids": [ev1.id, format!(" {} ", ev2.id), ev1.id]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        verified.status(),
        StatusCode::OK,
        "{}",
        body_text(verified).await
    );
    let verified = body_json(verified).await;
    assert_eq!(verified["finding"]["verification_status"], "verified");
    assert_eq!(verified["finding"]["poe_level"], "exploit");
    assert_eq!(verified["finding"]["verified_by"], "human");
    assert_eq!(verified["finding"]["evidence_ids"], json!([ev1.id.clone(), ev2.id.clone()]));
    assert_eq!(verified["verification"]["action"], "verify");

    // false_positive 必须写原因
    let bad = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/findings/{finding_id}/verification"),
            json!({ "status": "false_positive" }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    // 发起重测：创建白板任务并把 finding 置为 needs_retest
    let retest = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/findings/{finding_id}/retest"),
            json!({ "instruction": "用两个并发请求复测" }),
        ))
        .await
        .unwrap();
    assert_eq!(
        retest.status(),
        StatusCode::CREATED,
        "{}",
        body_text(retest).await
    );
    let retest = body_json(retest).await;
    assert_eq!(retest["finding"]["verification_status"], "needs_retest");
    assert_eq!(retest["finding"]["retest_count"], 1);
    assert_eq!(retest["finding"]["retest_task_id"], retest["task"]["id"]);
    assert_eq!(retest["task"]["status"], "pending");
    assert_eq!(retest["verification"]["action"], "retest_requested");

    // 历史
    let history = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/findings/{finding_id}/verifications")))
            .await
            .unwrap(),
    )
    .await;
    let actions: Vec<&str> = history["verifications"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["action"].as_str())
        .collect();
    assert!(actions.contains(&"verify"), "{history}");
    assert!(actions.contains(&"retest_requested"), "{history}");

    // board 里读到更新后的 finding 字段
    let board = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/board")))
            .await
            .unwrap(),
    )
    .await;
    let finding = board["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == finding_id)
        .unwrap();
    assert_eq!(finding["verification_status"], "needs_retest");
    assert_eq!(finding["poe_level"], "exploit");

    // 会话级 target scope 覆盖
    let scope = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/scope")))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(scope["inherited"], true);
    let updated = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            &format!("/api/sessions/{session_id}/scope"),
            json!({ "targets": ["example.com", "*.internal.test"] }),
        ))
        .await
        .unwrap();
    assert_eq!(
        updated.status(),
        StatusCode::OK,
        "{}",
        body_text(updated).await
    );
    let updated = body_json(updated).await;
    assert_eq!(updated["inherited"], false);
    assert_eq!(
        updated["effective_targets"],
        json!(["example.com", "*.internal.test"])
    );
    let bad = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            &format!("/api/sessions/{session_id}/scope"),
            json!({ "targets": ["ftp://example.com"] }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let cleared = body_json(
        harness
            .app
            .clone()
            .oneshot(delete_req(
                &harness,
                &format!("/api/sessions/{session_id}/scope"),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(cleared["inherited"], true);

    // 设置校验：非法 target_scope JSON 被拒
    let bad = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": { "tools.target_scope": "not-json" } }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    // 审批决定审计（decided_by）
    harness
        .state
        .store
        .insert_approval_decision(wc_store::NewApprovalDecision {
            approval_id: None,
            session_id: session_id.clone(),
            run_id: Some("r_1".into()),
            tool_name: "bash".into(),
            args_hash: Some("hash".into()),
            risk: Some("high".into()),
            rule_hit: Some("risk_ceiling".into()),
            decision: "allow_once".into(),
            decided_by: "turbo".into(),
            reason: None,
            details_json: None,
        })
        .await
        .unwrap();
    let history = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!(
                "/api/approvals/history?session_id={session_id}"
            )))
            .await
            .unwrap(),
    )
    .await;
    let decision = &history["decisions"][0];
    assert_eq!(decision["decided_by"], "turbo");
    assert_eq!(decision["decision"], "allow_once");
    assert_eq!(decision["tool_name"], "bash");
}

// ================================================================ 0.2.0 B2：配置导出/导入/重置/预设

fn setting_item<'a>(settings: &'a Value, key: &str) -> &'a Value {
    settings["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["key"] == key)
        .unwrap_or_else(|| panic!("settings 缺少 {key}"))
}

#[tokio::test]
async fn settings_export_import_reset_and_presets() {
    let harness = harness();

    // 改几个键：一个白名单内（allow_risk）、一个白名单外（approval_rules）、一个普通串
    let put = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": {
                "tools.allow_risk": "low",
                "tools.approval_rules": "[{\"id\":\"approve-ssh\",\"rule\":{\"kind\":\"string\",\"pattern\":\"ssh\"}}]",
                "workspace.default_cwd": "/tmp/ws"
            }}),
        ))
        .await
        .unwrap();
    assert_eq!(put.status(), StatusCode::OK);

    // 导出只含已修改的覆盖项
    let export = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/settings/export"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(export["version"], 1);
    assert_eq!(export["settings"]["tools.allow_risk"], "low");
    assert_eq!(export["settings"]["workspace.default_cwd"], "/tmp/ws");
    assert!(
        export["settings"]
            .get("context.compaction.percent")
            .is_none(),
        "未修改的键不应导出: {export}"
    );

    // 导入含非法项 + replace：整单拒绝且零改动（校验在清空之前）
    let bad = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/settings/import",
            json!({
                "settings": { "tools.allow_risk": "low", "tools.deny_rules": "{oops" },
                "mode": "replace"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let bad = body_json(bad).await;
    assert_eq!(bad["error"]["field"], "tools.deny_rules", "{bad}");
    let unchanged = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/settings"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        setting_item(&unchanged, "workspace.default_cwd")["value"],
        "/tmp/ws",
        "校验失败不得先清空已有覆盖"
    );

    // replace 导入：只保留文件里的键，其余回默认
    let replaced = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/settings/import",
            json!({
                "settings": { "workspace.default_cwd": "/tmp/ws2", "memory.recall_half_life_days": 45 },
                "mode": "replace"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(replaced.status(), StatusCode::OK);
    let replaced = body_json(replaced).await;
    assert_eq!(replaced["imported"]["mode"], "replace");
    assert_eq!(replaced["imported"]["applied"], 2);
    assert_eq!(
        setting_item(&replaced, "workspace.default_cwd")["value"],
        "/tmp/ws2"
    );
    assert_eq!(
        setting_item(&replaced, "memory.recall_half_life_days")["value"],
        45
    );
    assert_eq!(
        setting_item(&replaced, "workspace.default_cwd")["source"],
        "db"
    );
    assert_eq!(
        setting_item(&replaced, "tools.approval_rules")["source"],
        "default",
        "replace 后未出现的键应回默认"
    );

    // 单项恢复默认
    let reset = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/settings/reset",
                json!({ "keys": ["workspace.default_cwd"] }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        setting_item(&reset, "workspace.default_cwd")["source"],
        "default"
    );
    assert_eq!(
        setting_item(&reset, "memory.recall_half_life_days")["source"],
        "db",
        "只重置指定键"
    );

    // 未知键重置 → 400
    let unknown = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/settings/reset",
            json!({ "keys": ["no.such.key"] }),
        ))
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);

    // 预设列表：白名单不含审批/硬拒规则与目标范围
    let presets = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/settings/presets"))
            .await
            .unwrap(),
    )
    .await;
    let ids: Vec<&str> = presets["presets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|preset| preset["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"strict_security"), "{presets}");
    for forbidden in [
        "tools.approval_rules",
        "tools.deny_rules",
        "tools.target_scope",
    ] {
        assert!(
            presets["keys"]
                .as_array()
                .unwrap()
                .iter()
                .all(|key| key != forbidden),
            "预设白名单不应包含 {forbidden}"
        );
    }

    // 预览（dry_run）只算差异不写入
    let preview = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/settings/presets/strict_security/apply",
                json!({ "dry_run": true }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["applied"], false);
    assert!(
        preview["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|change| change["key"] == "tools.allow_risk" && change["to"] == "low"),
        "{preview}"
    );
    let still = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/settings"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        setting_item(&still, "tools.allow_risk")["value"],
        "medium",
        "dry_run 不得写入"
    );

    // 设置非白名单键后应用预设：白名单外保持原值
    let setup = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/settings",
            json!({ "patch": {
                "tools.deny_rules": "[{\"id\":\"deny-custom\",\"rule\":{\"kind\":\"string\",\"pattern\":\"mkfs\"}}]",
                "tools.target_scope": "[\"example.com\"]"
            }}),
        ))
        .await
        .unwrap();
    assert_eq!(setup.status(), StatusCode::OK);
    let applied = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/settings/presets/strict_security/apply",
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(applied.status(), StatusCode::OK);
    let applied = body_json(applied).await;
    assert_eq!(applied["applied"], true);
    let final_settings = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/settings"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        setting_item(&final_settings, "tools.allow_risk")["value"],
        "low"
    );
    assert_eq!(setting_item(&final_settings, "tools.turbo")["value"], false);
    assert_eq!(
        setting_item(&final_settings, "tools.target_scope_mode")["value"],
        "deny"
    );
    assert!(
        setting_item(&final_settings, "tools.deny_rules")["value"]
            .as_str()
            .unwrap()
            .contains("deny-custom"),
        "预设不得改动硬拒规则"
    );
    assert_eq!(
        setting_item(&final_settings, "tools.target_scope")["value"],
        "[\"example.com\"]",
        "预设不得改动目标范围"
    );

    // 未知预设 → 404
    let missing = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/settings/presets/nope/apply",
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

// ================================================================ 0.2.0 B2：候选批量 + 召回记录 + 健康体检

#[tokio::test]
async fn memory_bulk_candidates_and_recall_records() {
    let harness = harness();

    async fn add_candidate(harness: &Harness, accepted: &str, edited: &str) -> String {
        let created = body_json(
            harness
                .app
                .clone()
                .oneshot(post_json(
                    harness,
                    "/api/memory",
                    json!({ "text": accepted, "kind": "fact" }),
                ))
                .await
                .unwrap(),
        )
        .await;
        let id = created["entry"]["id"].as_str().unwrap().to_string();
        let patched = harness
            .app
            .clone()
            .oneshot(patch_json(
                harness,
                &format!("/api/memory/{id}"),
                json!({ "text": edited }),
            ))
            .await
            .unwrap();
        assert_eq!(patched.status(), StatusCode::OK);
        let patched = body_json(patched).await;
        assert_eq!(patched["entry"]["status"], "candidate");
        id
    }

    let id1 = add_candidate(&harness, "候选一原始", "候选一编辑").await;
    let id2 = add_candidate(&harness, "候选二原始", "候选二编辑").await;

    // 空 ids → 400；非法 action → 400
    let empty = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/memory/bulk",
            json!({ "ids": [], "action": "accept" }),
        ))
        .await
        .unwrap();
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
    let bad_action = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/memory/bulk",
            json!({ "ids": [id1, id2], "action": "explode" }),
        ))
        .await
        .unwrap();
    assert_eq!(bad_action.status(), StatusCode::BAD_REQUEST);

    // 批量接受：两条合法 + 一条不存在 → 逐条结果，不整体失败
    let bulk = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/memory/bulk",
                json!({ "ids": [id1, id2, "mem_missing"], "action": "accept" }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(bulk["action"], "accept");
    assert_eq!(bulk["applied"], 2, "{bulk}");
    assert_eq!(bulk["failed"], 1, "{bulk}");
    let results = bulk["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[2]["id"], "mem_missing");
    assert_eq!(results[2]["ok"], false);

    let listed = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/memory?scope=long_term&status=accepted"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(listed["entries"].as_array().unwrap().len(), 2);

    // 批量拒绝 → 批量删除
    let rejected = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/memory/bulk",
                json!({ "ids": [id2], "action": "reject" }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(rejected["applied"], 1);
    let deleted = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/memory/bulk",
                json!({ "ids": [id2], "action": "delete" }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(deleted["applied"], 1);
    let remaining = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/memory?scope=long_term"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(remaining["entries"].as_array().unwrap().len(), 1);
    assert_eq!(remaining["entries"][0]["id"], id1);

    // 召回记录：直接经 MemoryStore 写入一条，再经 API 读回
    let memory_store = wc_server::memory::SqliteMemoryStore::new(harness.state.store.clone());
    wc_agent::MemoryStore::record_recall(
        &memory_store,
        wc_agent::memory::RecallRecord {
            session_id: "s_recall".into(),
            run_id: Some("r_recall".into()),
            query: "部署流程".into(),
            injected_ids: vec![id1.clone()],
            candidates_count: 3,
            injected_count: 1,
            block_tokens: 42,
        },
    )
    .await
    .unwrap();
    let recalls = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/memory/recalls?session_id=s_recall"))
            .await
            .unwrap(),
    )
    .await;
    let rows = recalls["recalls"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{recalls}");
    assert_eq!(rows[0]["session_id"], "s_recall");
    assert_eq!(rows[0]["run_id"], "r_recall");
    assert_eq!(rows[0]["query"], "部署流程");
    assert_eq!(rows[0]["injected_ids"], json!([id1]));
    assert_eq!(rows[0]["candidates_count"], 3);
    assert_eq!(rows[0]["injected_count"], 1);
    assert_eq!(rows[0]["block_tokens"], 42);
    // 其他会话过滤掉
    let none = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/memory/recalls?session_id=other"))
            .await
            .unwrap(),
    )
    .await;
    assert!(none["recalls"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn health_reports_config_issues_for_empty_harness() {
    let harness = harness();
    let health = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/health"))
            .await
            .unwrap(),
    )
    .await;
    let issues = health["config_issues"]
        .as_array()
        .expect("health 应有 config_issues 数组");
    assert!(
        issues
            .iter()
            .any(|issue| issue["key"] == "roles.approver" && issue["level"] == "warning"),
        "空配置应提示未绑定 approver: {health}"
    );
}

#[tokio::test]
async fn export_archive_includes_reviews_json_with_finding_verification() {
    let harness = harness();
    harness
        .state
        .store
        .create_session("s_exp", Some("导出会话"), None)
        .await
        .unwrap();
    let created = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/sessions/s_exp/findings",
                json!({ "kind": "risk", "content": "并发登录竞态" }),
            ))
            .await
            .unwrap(),
    )
    .await;
    let finding_id = created["finding"]["id"].as_str().unwrap().to_string();
    let verified = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/findings/{finding_id}/verification"),
            json!({ "status": "verified", "poe_level": "exploit", "note": "已复现", "actor": "alice" }),
        ))
        .await
        .unwrap();
    assert_eq!(verified.status(), StatusCode::OK);

    let exported = harness
        .app
        .clone()
        .oneshot(post_json(&harness, "/api/sessions/s_exp/export", json!({})))
        .await
        .unwrap();
    assert_eq!(exported.status(), StatusCode::OK);
    let bytes = exported.into_body().collect().await.unwrap().to_bytes();
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
    let mut read_entry = |name: &str| -> String {
        let mut file = archive
            .by_name(name)
            .unwrap_or_else(|error| panic!("缺少 {name}: {error}"));
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text).unwrap();
        text
    };
    let manifest: Value = serde_json::from_str(&read_entry("manifest.json")).unwrap();
    assert_eq!(manifest["counts"]["finding_reviews"], 1, "{manifest}");
    assert!(
        manifest["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file == "reviews.json"),
        "{manifest}"
    );
    let reviews: Value = serde_json::from_str(&read_entry("reviews.json")).unwrap();
    let rows = reviews.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{reviews}");
    let row = &rows[0];
    assert_eq!(row["finding_id"], finding_id);
    assert_eq!(row["kind"], "risk");
    assert_eq!(row["content"], "并发登录竞态");
    assert_eq!(row["verification_status"], "verified");
    assert_eq!(row["poe_level"], "exploit");
    assert_eq!(row["verification_note"], "已复现");
    assert_eq!(row["verified_by"], "alice");
    assert!(row["verified_at"].as_str().is_some_and(|at| !at.is_empty()));
}

#[tokio::test]
async fn security_0_3_tool_env_end_to_end() {
    use wc_tools::ToolEnv;

    let h = harness();
    let sid = "s_sec_e2e";
    h.state
        .store
        .create_session(sid, Some("安全测试"), None)
        .await
        .unwrap();
    let env = wc_server::tool_env::ServerToolEnv::new(
        h.state.clone(),
        sid.to_string(),
        Default::default(),
        "[]".to_string(),
        Arc::new(std::sync::RwLock::new(wc_tools::TargetScope::empty())),
        h.state.rate_limiter.clone(),
    );

    let scope = env
        .invoke(
            "scope_add",
            json!({"entries": ["example.com"], "reason": "授权书 #1"}),
        )
        .await
        .unwrap();
    assert_eq!(scope["added"][0], "example.com");
    let scope_list = env.invoke("scope_list", json!({})).await.unwrap();
    assert_eq!(scope_list["entries"][0], "example.com");

    let upsert = env
        .invoke(
            "asset_upsert",
            json!({"assets": [{"kind": "domain", "value": "Example.COM",
                "facts": [{"fact_type": "fingerprint", "value": "nginx"}]}]}),
        )
        .await
        .unwrap();
    assert_eq!(upsert["results"][0]["value"], "example.com");
    let asset_id = upsert["results"][0]["id"].as_str().unwrap().to_string();
    let queried = env
        .invoke(
            "asset_query",
            json!({"q": "type:domain", "include_facts": true}),
        )
        .await
        .unwrap();
    assert_eq!(queried["count"], 1);
    assert_eq!(queried["assets"][0]["facts"][0]["value"], "nginx");

    // P1-1：显式 evidence_ids 必须存在于本会话，否则直接报错不落库
    let invalid = env
        .invoke(
            "finding_record",
            json!({"content": "测试发现", "poe": "poc", "evidence_ids": ["ev_missing"]}),
        )
        .await;
    assert!(invalid.is_err(), "不存在的证据 id 应被拒绝: {invalid:?}");
    let finding = env
        .invoke("finding_record", json!({"content": "测试发现", "poe": "poc"}))
        .await
        .unwrap();
    let finding_id = finding["id"].as_str().unwrap().to_string();

    let ev = h
        .state
        .store
        .write_evidence(
            &h.state.paths.evidence_dir,
            wc_store::NewEvidence {
                node_key: None,
                session_id: sid.to_string(),
                run_id: None,
                tool_call_id: None,
                kind: "tool_output".into(),
                bytes: b"hello evidence".to_vec(),
                mime: None,
                meta_json: None,
            },
        )
        .await
        .unwrap();
    let bound = env
        .invoke(
            "finding_bind_evidence",
            json!({"id": finding_id, "evidence_ids": [ev.id]}),
        )
        .await
        .unwrap();
    assert!(
        bound["review"]["evidence_ids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item == &json!(ev.id))
    );
    let got = env
        .invoke("evidence_get", json!({"id": ev.id}))
        .await
        .unwrap();
    assert_eq!(got["content"], "hello evidence");
    let search = env
        .invoke("evidence_search", json!({"q": "tool_output"}))
        .await
        .unwrap();
    assert_eq!(search["count"], 1);

    let traffic = env
        .invoke(
            "traffic_add",
            json!({"direction": "response", "endpoint": "https://example.com/", "status_code": 200, "raw": "HTTP/1.1 200 OK\r\n\r\nhello"}),
        )
        .await
        .unwrap();
    let traffic_get = env
        .invoke("traffic_get", json!({"id": traffic["id"]}))
        .await
        .unwrap();
    assert!(traffic_get["content"].as_str().unwrap().contains("200 OK"));
    let traffic_search = env
        .invoke("traffic_search", json!({"direction": "response"}))
        .await
        .unwrap();
    assert_eq!(traffic_search["count"], 1);

    let report = env
        .invoke("report_render", json!({"title": "E2E"}))
        .await
        .unwrap();
    assert!(report["markdown"].as_str().unwrap().contains(&finding_id));
    assert!(report["markdown"].as_str().unwrap().contains("example.com"));

    let context = env
        .invoke("retest_context", json!({"finding_id": finding_id}))
        .await
        .unwrap();
    assert_eq!(context["finding"]["id"], finding_id);
    let updated = env
        .invoke(
            "finding_update",
            json!({"id": finding_id, "poe_level": "confirmed"}),
        )
        .await
        .unwrap();
    assert_eq!(updated["review"]["poe_level"], "confirmed");
    let retest = env
        .invoke(
            "retest_result",
            json!({"finding_id": finding_id, "verdict": "fixed", "summary": "补丁已验证"}),
        )
        .await
        .unwrap();
    // P0-9：复测结果写 fix_status，不篡改漏洞真实性核验状态
    assert_eq!(retest["review"]["verification_status"], "unverified");
    assert_eq!(retest["fix_status"], "fixed");
    assert_eq!(retest["review"]["retest_count"], 1);
    let stored_finding = h
        .state
        .store
        .get_board_finding(&finding_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_finding.fix_status.as_deref(), Some("fixed"));

    let overview = env.invoke("task_overview", json!({})).await.unwrap();
    assert_eq!(overview["assets"]["total"], 1);
    let coverage = env.invoke("coverage_report", json!({})).await.unwrap();
    assert_eq!(coverage["assets_total"], 1);
    assert_eq!(coverage["covered"], 1);
    assert!(!asset_id.is_empty());
}

#[tokio::test]
async fn plan_context_filters_assets_by_scope_and_reports_uncovered() {
    use wc_tools::ToolEnv;

    let h = harness();
    let sid = "s_plan_ctx";
    h.state
        .store
        .create_session(sid, Some("规划上下文"), None)
        .await
        .unwrap();
    let env = wc_server::tool_env::ServerToolEnv::new(
        h.state.clone(),
        sid.to_string(),
        Default::default(),
        r#"["example.com"]"#.to_string(),
        Arc::new(std::sync::RwLock::new(wc_tools::TargetScope::empty())),
        h.state.rate_limiter.clone(),
    );
    env.invoke(
        "asset_upsert",
        json!({"assets": [
            {"kind": "domain", "value": "example.com"},
            {"kind": "domain", "value": "evil.test"},
            {"kind": "endpoint", "value": "https://example.com:8443/api/order"}
        ]}),
    )
    .await
    .unwrap();
    env.invoke(
        "finding_record",
        json!({"content": "登录态可复用", "kind": "insight"}),
    )
    .await
    .unwrap();

    let context = env.invoke("plan_context", json!({})).await.unwrap();
    assert_eq!(context["scope_entries"][0], "example.com");
    assert_eq!(context["scope_mode"], "approval");
    let assets = context["assets"].as_array().unwrap();
    assert_eq!(
        assets.len(),
        2,
        "范围外资产 evil.test 不应进入规划上下文: {assets:?}"
    );
    assert!(
        assets
            .iter()
            .all(|item| item["value"].as_str().unwrap() != "evil.test")
    );
    assert_eq!(context["coverage"]["assets_total"], 2);
    assert_eq!(context["coverage"]["covered"], 0);
    assert_eq!(context["coverage"]["uncovered"], 2);
    assert_eq!(context["uncovered_assets"].as_array().unwrap().len(), 2);
    assert_eq!(context["findings"][0]["content"], "登录态可复用");

    // 给其中一个资产加事实后视为已覆盖，事实随上下文交给 planner
    let target_id = assets
        .iter()
        .find(|item| item["kind"] == "domain")
        .and_then(|item| item["id"].as_str())
        .unwrap()
        .to_string();
    env.invoke(
        "asset_upsert",
        json!({"assets": [{"kind": "domain", "value": "example.com",
            "facts": [{"fact_type": "fingerprint", "value": "nginx/1.24"}]}]}),
    )
    .await
    .unwrap();
    let context = env.invoke("plan_context", json!({})).await.unwrap();
    assert_eq!(context["coverage"]["covered"], 1);
    assert_eq!(context["coverage"]["uncovered"], 1);
    let covered = context["assets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == target_id.as_str())
        .unwrap();
    assert_eq!(covered["facts"][0]["value"], "nginx/1.24");
}

#[tokio::test]
async fn exploration_view_reports_facts_lineage_anchors_and_coverage() {
    use wc_tools::ToolEnv;

    let h = harness();
    let sid = "s_exploration";
    h.state
        .store
        .create_session(sid, Some("探索图"), None)
        .await
        .unwrap();
    let env = wc_server::tool_env::ServerToolEnv::new(
        h.state.clone(),
        sid.to_string(),
        Default::default(),
        r#"["example.com"]"#.to_string(),
        Arc::new(std::sync::RwLock::new(wc_tools::TargetScope::empty())),
        h.state.rate_limiter.clone(),
    );
    let upsert = env
        .invoke(
            "asset_upsert",
            json!({"assets": [
                {"kind": "domain", "value": "example.com"},
                {"kind": "endpoint", "value": "https://example.com/api/order"}
            ]}),
        )
        .await
        .unwrap();
    let endpoint_id = upsert["results"][1]["id"].as_str().unwrap().to_string();

    // 非法资产 / 非法种类被拒绝
    assert!(
        env.invoke(
            "fact_record",
            json!({"content": "x", "asset_ids": ["asset_ghost"]})
        )
        .await
        .is_err()
    );
    assert!(
        env.invoke("fact_record", json!({"content": "x", "kind": "bogus"}))
            .await
            .is_err()
    );

    let fact = env
        .invoke(
            "fact_record",
            json!({
                "content": "低权用户可读取 /api/order/1001 他人订单",
                "kind": "fact",
                "asset_ids": [endpoint_id],
                "evidence_ids": ["ev_1"],
                "node_key": "T1"
            }),
        )
        .await
        .unwrap();
    let fact_id = fact["id"].as_str().unwrap().to_string();
    let negative = env
        .invoke(
            "fact_record",
            json!({
                "content": "SSRF 已否定：内网地址被过滤",
                "kind": "negative",
                "asset_ids": [endpoint_id],
                "node_key": "T1"
            }),
        )
        .await
        .unwrap();
    assert_eq!(negative["kind"], "negative");

    // graph_overview：事实统计 + 覆盖摘要（被测节点）
    let overview = env.invoke("graph_overview", json!({})).await.unwrap();
    assert_eq!(overview["facts"]["total"], 2);
    assert_eq!(overview["facts"]["confirmed"], 1);
    assert_eq!(overview["facts"]["negative"], 1);
    let endpoint_summary = overview["assets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == endpoint_id.as_str())
        .unwrap();
    assert_eq!(endpoint_summary["covered"], true);
    assert_eq!(endpoint_summary["tested_by"][0], "T1");
    assert_eq!(endpoint_summary["facts_count"], 2);
    assert_eq!(endpoint_summary["negative_count"], 1);
    assert_eq!(overview["uncovered_assets"].as_array().unwrap().len(), 1);

    // node_detail：事实详情 + 血缘边 + 锚点
    let detail = env
        .invoke("node_detail", json!({"fact_id": fact_id}))
        .await
        .unwrap();
    assert_eq!(detail["fact"]["id"], fact_id);
    assert_eq!(detail["anchors"][0]["asset_id"], endpoint_id);
    assert!(
        detail["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| edge["src_type"] == "node"
                && edge["src_id"] == "T1"
                && edge["rel"] == "yields"
                && edge["dst_id"] == fact_id),
        "{detail}"
    );
    assert!(env.invoke("node_detail", json!({})).await.is_err());

    // untested_assets：只有 domain 未覆盖
    let untested = env.invoke("untested_assets", json!({})).await.unwrap();
    assert_eq!(untested["count"], 1);
    assert_eq!(untested["assets"][0]["value"], "example.com");

    // 发现写入探索图（kind=finding + 锚点 + proves 边），覆盖报告带 tested_by
    let finding = env
        .invoke(
            "finding_record",
            json!({
                "content": "订单接口存在越权读取",
                "kind": "finding",
                "asset_ids": [endpoint_id],
                "node_key": "T1"
            }),
        )
        .await
        .unwrap();
    assert!(finding["fact_id"].as_str().is_some());
    let coverage = env.invoke("coverage_report", json!({})).await.unwrap();
    assert_eq!(coverage["assets_total"], 2);
    assert_eq!(coverage["covered"], 1);
    let covered = coverage["covered_assets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == endpoint_id.as_str())
        .unwrap();
    assert_eq!(covered["tested_by"][0], "T1");
    assert_eq!(covered["findings_count"], 1);
    assert_eq!(covered["negative_count"], 1);

    // HTTP 接口返回同一份探索视图（Web 计划页用）
    let response = h
        .app
        .clone()
        .oneshot(get(&format!("/api/sessions/{sid}/exploration")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let view = body_json(response).await;
    assert_eq!(view["facts"].as_array().unwrap().len(), 3);
    assert!(
        view["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| edge["rel"] == "proves" && edge["src_id"] == "T1"),
        "{view}"
    );
    assert_eq!(view["coverage"]["covered"], 1);
    assert_eq!(view["coverage"]["uncovered"], 1);
    let covered_view = view["coverage"]["assets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == endpoint_id.as_str())
        .unwrap();
    assert_eq!(covered_view["covered"], true);
    assert_eq!(covered_view["tested_by"][0], "T1");
    assert_eq!(view["findings"][0]["content"], "订单接口存在越权读取");
    assert_eq!(view["findings"][0]["kind"], "finding");
}

#[tokio::test]
async fn board_finding_assets_sync_to_exploration_and_board_view() {
    let harness = harness();
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "board-facts" }),
        ))
        .await
        .unwrap();
    let session_id = body_json(created).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let asset = harness
        .state
        .store
        .upsert_asset(wc_store::NewAsset {
            created_session_id: Some(session_id.clone()),
            kind: "endpoint".into(),
            value: "https://example.com/admin".into(),
            label: Some("管理后台".into()),
            attributes_json: None,
            source_tool: None,
            evidence_id: None,
        })
        .await
        .unwrap();
    // 未知资产 id 被校验拒绝
    let bad = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/findings"),
            json!({ "content": "x", "asset_ids": ["asset_ghost"] }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    // 带锚定资产新增情报：写入白板 + 探索图（finding 事实 + 锚点）
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/findings"),
            json!({
                "kind": "risk",
                "content": "管理后台暴露",
                "asset_ids": [asset.id]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        created.status(),
        StatusCode::CREATED,
        "{}",
        body_text(created).await
    );
    let payload = body_json(created).await;
    assert!(payload["fact_id"].as_str().is_some());

    // /board 给数据共享看板返回 facts / assets / coverage
    let board = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/sessions/{session_id}/board")))
        .await
        .unwrap();
    assert_eq!(board.status(), StatusCode::OK);
    let board = body_json(board).await;
    assert_eq!(board["facts"][0]["kind"], "finding");
    assert_eq!(board["facts"][0]["asset_ids"][0], asset.id);
    assert_eq!(board["coverage"]["assets_total"], 1);
    assert_eq!(board["coverage"]["covered"], 1);
    assert!(
        board["assets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == asset.id.as_str())
    );

    // 探索视图里能看到 finding 锚点与覆盖计数
    let view = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/sessions/{session_id}/exploration")))
        .await
        .unwrap();
    let view = body_json(view).await;
    assert!(
        view["anchors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|anchor| anchor["node_type"] == "finding"
                && anchor["asset_id"] == asset.id.as_str()),
        "{view}"
    );
    assert_eq!(view["coverage"]["assets"][0]["findings_count"], 1);
}

#[tokio::test]
async fn export_archive_includes_exploration_json() {
    let harness = harness();
    harness
        .state
        .store
        .create_session("s_exp_graph", Some("探索导出"), None)
        .await
        .unwrap();
    let asset = harness
        .state
        .store
        .upsert_asset(wc_store::NewAsset {
            created_session_id: Some("s_exp_graph".into()),
            kind: "endpoint".into(),
            value: "https://example.com/admin".into(),
            label: Some("管理后台".into()),
            attributes_json: None,
            source_tool: None,
            evidence_id: None,
        })
        .await
        .unwrap();
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions/s_exp_graph/findings",
            json!({ "kind": "risk", "content": "管理后台暴露", "asset_ids": [asset.id] }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);

    let exported = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions/s_exp_graph/export",
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(exported.status(), StatusCode::OK);
    let bytes = exported.into_body().collect().await.unwrap().to_bytes();
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
    let mut read_entry = |name: &str| -> String {
        let mut file = archive
            .by_name(name)
            .unwrap_or_else(|error| panic!("缺少 {name}: {error}"));
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text).unwrap();
        text
    };
    let manifest: Value = serde_json::from_str(&read_entry("manifest.json")).unwrap();
    assert_eq!(manifest["counts"]["exploration_facts"], 1, "{manifest}");
    assert_eq!(manifest["counts"]["assets"], 1, "{manifest}");
    assert!(
        manifest["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file == "exploration.json"),
        "{manifest}"
    );
    let exploration: Value = serde_json::from_str(&read_entry("exploration.json")).unwrap();
    assert_eq!(exploration["facts"][0]["kind"], "finding");
    assert_eq!(exploration["facts"][0]["content"], "管理后台暴露");
    assert_eq!(exploration["coverage"]["covered"], 1);
    assert!(
        exploration["anchors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|anchor| anchor["node_type"] == "finding")
    );
}

#[tokio::test]
async fn global_asset_library_asset_groups_and_session_authorization() {
    let harness = harness();

    // 0) 独立创建会话（先不绑定任何资产组）
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "asset-groups" }),
        ))
        .await
        .unwrap();
    let session_id = body_json(created).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 1) 全局资产库登记：非法类型 400；正常 201（无会话归属）
    let bad = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/assets",
            json!({ "kind": "bogus", "value": "x" }),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let created_asset = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/assets",
            json!({ "kind": "endpoint", "value": "https://example.com/admin", "label": "管理后台" }),
        ))
        .await
        .unwrap();
    assert_eq!(
        created_asset.status(),
        StatusCode::CREATED,
        "{}",
        body_text(created_asset).await
    );
    let created_asset = body_json(created_asset).await;
    let asset_id = created_asset["asset"]["id"].as_str().unwrap().to_string();
    assert_eq!(created_asset["asset"]["label"], "管理后台");
    assert_eq!(created_asset["asset"]["source_tool"], "user");
    assert!(created_asset["asset"]["created_session_id"].is_null());
    // 第二个资产（不进组，用来验证授权隔离）
    let other = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/assets",
                json!({ "kind": "ip", "value": "10.9.9.9" }),
            ))
            .await
            .unwrap(),
    )
    .await;
    let other_id = other["asset"]["id"].as_str().unwrap().to_string();

    // 2) 改名称（空 body 拒绝）
    let empty_patch = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/assets/{asset_id}"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(empty_patch.status(), StatusCode::BAD_REQUEST);
    let patched = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/assets/{asset_id}"),
            json!({ "label": "后台入口" }),
        ))
        .await
        .unwrap();
    assert_eq!(patched.status(), StatusCode::OK);
    assert_eq!(body_json(patched).await["asset"]["label"], "后台入口");

    // 3) 追加事实
    let fact = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/assets/{asset_id}/facts"),
            json!({ "fact_type": "fingerprint", "value": "nginx/1.24" }),
        ))
        .await
        .unwrap();
    assert_eq!(fact.status(), StatusCode::CREATED);
    let fact_id = body_json(fact).await["fact"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 4) 资产库独立列表（无需会话）：带事实、组归属为空
    let library = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/assets?kind=endpoint&q=admin"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(library["count"], 1, "{library}");
    assert_eq!(library["assets"][0]["id"], asset_id);
    assert_eq!(library["assets"][0]["label"], "后台入口");
    assert_eq!(library["assets"][0]["asset_facts"][0]["value"], "nginx/1.24");
    assert!(library["assets"][0]["groups"].as_array().unwrap().is_empty());

    // 5) 未绑定资产组：授权资产为空，探索图无资产，引用库内资产被拒
    let unbound = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/asset-groups")))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(unbound["authorized_assets_count"], 0);
    assert!(unbound["group_ids"].as_array().unwrap().is_empty());
    let exploration = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/exploration")))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(exploration["coverage"]["assets_total"], 0);
    let denied = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/findings"),
            json!({ "kind": "risk", "content": "未授权资产", "asset_ids": [asset_id] }),
        ))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::BAD_REQUEST, "未绑定组不能引用资产");

    // 6) 资产组 CRUD：重名拒绝；建组 → 加成员
    let group1 = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/asset-groups",
                json!({ "name": "核心资产", "description": "核心业务" }),
            ))
            .await
            .unwrap(),
    )
    .await;
    let group1_id = group1["group"]["id"].as_str().unwrap().to_string();
    let duplicate = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/asset-groups",
            json!({ "name": "核心资产" }),
        ))
        .await
        .unwrap();
    assert_eq!(duplicate.status(), StatusCode::BAD_REQUEST, "组名唯一");
    let members = body_json(
        harness
            .app
            .clone()
            .oneshot(put_json(
                &harness,
                &format!("/api/asset-groups/{group1_id}/members"),
                json!({ "asset_ids": [asset_id] }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(members["group"]["asset_ids"], json!([asset_id]));
    assert_eq!(members["group"]["asset_count"], 1);
    let bad_member = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            &format!("/api/asset-groups/{group1_id}/members"),
            json!({ "asset_ids": ["asset_missing"] }),
        ))
        .await
        .unwrap();
    assert_eq!(bad_member.status(), StatusCode::BAD_REQUEST);
    let library = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/assets?kind=endpoint&q=admin"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(library["assets"][0]["groups"][0]["name"], "核心资产");

    // 7) 会话绑定资产组 → 只授权组内资产
    let bound = body_json(
        harness
            .app
            .clone()
            .oneshot(put_json(
                &harness,
                &format!("/api/sessions/{session_id}/asset-groups"),
                json!({ "group_ids": [group1_id] }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(bound["group_ids"], json!([group1_id]));
    assert_eq!(bound["authorized_assets_count"], 1);
    let exploration = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/exploration")))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(exploration["coverage"]["assets_total"], 1);
    assert_eq!(exploration["coverage"]["covered"], 1, "有资产事实即覆盖");
    assert_eq!(exploration["coverage"]["assets"][0]["id"], asset_id);
    let denied = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/findings"),
            json!({ "kind": "risk", "content": "组外资产", "asset_ids": [other_id] }),
        ))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::BAD_REQUEST, "组外资产不能锚定");
    let finding = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/findings"),
            json!({ "kind": "risk", "content": "管理后台暴露", "asset_ids": [asset_id] }),
        ))
        .await
        .unwrap();
    assert_eq!(finding.status(), StatusCode::CREATED);
    let exploration = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/exploration")))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(exploration["coverage"]["assets"][0]["anchored"], true);
    assert_eq!(exploration["coverage"]["assets"][0]["findings_count"], 1);

    // 8) 多组绑定并集 + 解绑后收回授权
    let group2 = body_json(
        harness
            .app
            .clone()
            .oneshot(post_json(
                &harness,
                "/api/asset-groups",
                json!({ "name": "外网资产" }),
            ))
            .await
            .unwrap(),
    )
    .await;
    let group2_id = group2["group"]["id"].as_str().unwrap().to_string();
    let _ = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            &format!("/api/asset-groups/{group2_id}/members"),
            json!({ "asset_ids": [other_id] }),
        ))
        .await
        .unwrap();
    let two = body_json(
        harness
            .app
            .clone()
            .oneshot(put_json(
                &harness,
                &format!("/api/sessions/{session_id}/asset-groups"),
                json!({ "group_ids": [group1_id, group2_id] }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(two["authorized_assets_count"], 2);
    let one = body_json(
        harness
            .app
            .clone()
            .oneshot(put_json(
                &harness,
                &format!("/api/sessions/{session_id}/asset-groups"),
                json!({ "group_ids": [group1_id] }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(one["authorized_assets_count"], 1);
    let bad_group = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            &format!("/api/sessions/{session_id}/asset-groups"),
            json!({ "group_ids": ["agroup_missing"] }),
        ))
        .await
        .unwrap();
    assert_eq!(bad_group.status(), StatusCode::BAD_REQUEST);

    // 9) 删除事实；删除资产 → 组成员/锚点/探索视图同步清理
    let removed_fact = harness
        .app
        .clone()
        .oneshot(delete_req(
            &harness,
            &format!("/api/assets/{asset_id}/facts/{fact_id}"),
        ))
        .await
        .unwrap();
    assert_eq!(removed_fact.status(), StatusCode::OK);
    let library = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/assets?kind=endpoint&q=admin"))
            .await
            .unwrap(),
    )
    .await;
    assert!(
        library["assets"][0]["asset_facts"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let removed = harness
        .app
        .clone()
        .oneshot(delete_req(&harness, &format!("/api/assets/{asset_id}")))
        .await
        .unwrap();
    assert_eq!(removed.status(), StatusCode::OK);
    let after = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/assets?kind=endpoint&q=admin"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(after["count"], 0);
    let exploration = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/exploration")))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(exploration["coverage"]["assets_total"], 0);
    assert!(exploration["anchors"].as_array().unwrap().is_empty());
    let missing = harness
        .app
        .clone()
        .oneshot(patch_json(
            &harness,
            &format!("/api/assets/{asset_id}"),
            json!({ "label": "x" }),
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // 10) 删组同步解绑；创建会话时可直接带 asset_group_ids
    let removed_group = harness
        .app
        .clone()
        .oneshot(delete_req(&harness, &format!("/api/asset-groups/{group1_id}")))
        .await
        .unwrap();
    assert_eq!(removed_group.status(), StatusCode::OK);
    let after_groups = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/asset-groups")))
            .await
            .unwrap(),
    )
    .await;
    assert!(after_groups["group_ids"].as_array().unwrap().is_empty());

    let bad_session = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "bad-groups", "asset_group_ids": ["agroup_missing"] }),
        ))
        .await
        .unwrap();
    assert_eq!(bad_session.status(), StatusCode::BAD_REQUEST);
    let with_groups = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "with-groups", "asset_group_ids": [group2_id] }),
        ))
        .await
        .unwrap();
    assert_eq!(with_groups.status(), StatusCode::CREATED);
    let with_groups = body_json(with_groups).await;
    let with_groups_id = with_groups["session"]["id"].as_str().unwrap().to_string();
    let bound = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!(
                "/api/sessions/{with_groups_id}/asset-groups"
            )))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(bound["group_ids"], json!([group2_id]));
    assert_eq!(bound["authorized_assets_count"], 1, "自动获得组内 other 资产");
}

#[tokio::test]
async fn workspace_binding_archive_and_resource_toggle_end_to_end() {
    let harness = harness();
    let root = harness._dir.path().join("project-root");
    std::fs::create_dir_all(&root).unwrap();
    let root_text = root.to_string_lossy().replace('\\', "/");

    // 1. 绑定工作空间：自动信任 + 生成 AGENTS.md
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/workspaces",
            json!({ "name": "demo", "root_path": root_text }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED, "{}", body_text(created).await);
    let workspace = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/workspaces",
            json!({ "name": "dup", "root_path": root_text }),
        ))
        .await
        .unwrap();
    assert_eq!(workspace.status(), StatusCode::BAD_REQUEST, "同目录重复绑定应拒绝");
    let listed = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/workspaces"))
            .await
            .unwrap(),
    )
    .await;
    let row = &listed["workspaces"][0];
    assert_eq!(row["name"], "demo");
    assert_eq!(row["trusted"], true, "绑定即自动信任");
    assert_eq!(row["has_agents_md"], true);
    let workspace_id = row["id"].as_i64().unwrap();
    let agents = std::fs::read_to_string(root.join("AGENTS.md")).unwrap();
    assert!(agents.contains("wind-chalk:managed"));
    assert!(agents.contains("sessions/<YYYYMMDD-HHMMSS>"));
    assert!(agents.contains("scripts/"));
    assert!(agents.contains("approver"));

    // 2. 会话绑定工作空间（cwd = 工作空间根目录）
    let session = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "ws", "workspace_id": workspace_id }),
        ))
        .await
        .unwrap();
    assert_eq!(session.status(), StatusCode::CREATED);
    let session = body_json(session).await;
    let session_id = session["session"]["id"].as_str().unwrap().to_string();
    assert_eq!(session["session"]["workspace_id"], workspace_id);
    assert!(session["session"]["cwd"].as_str().unwrap().replace('\\', "/").ends_with("project-root"));
    let output_dir = wc_server::workspaces::session_output_dir(&harness.state.store, &session_id)
        .await
        .expect("应能解析会话时间产物目录");
    assert!(
        output_dir.starts_with(root.join("sessions")),
        "产物目录应在工作空间 sessions/ 下: {}",
        output_dir.display()
    );
    for sub in ["report", "scripts", "doc", "artifacts", "evidence"] {
        assert!(output_dir.join(sub).is_dir(), "缺少约定子目录 {sub}");
    }

    // 3. 归档 → 只读 → 取消归档
    let archived = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/archive"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(archived.status(), StatusCode::OK);
    let archived = body_json(archived).await;
    assert!(archived["session"]["archived_at"].is_string());
    let blocked = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/messages"),
            json!({ "content": "hi" }),
        ))
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::CONFLICT, "归档会话只读");
    let current = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/sessions?archived=0"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(current["sessions"].as_array().unwrap().len(), 0, "当前会话不含归档");
    let history = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/sessions?archived=1"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(history["sessions"].as_array().unwrap().len(), 1, "历史归档可查看");
    let restored = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/unarchive"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(restored.status(), StatusCode::OK);
    assert!(body_json(restored).await["session"]["archived_at"].is_null());

    // 4. 提示资源：内置技能可查看正文、可停用/启用
    let detail = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/skills/port-service-enum?scope=builtin"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(detail["resource"]["editable"], false);
    assert!(detail["resource"]["content"].as_str().unwrap().contains("port_scan"));
    let disabled = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/skills/port-service-enum/enabled",
            json!({ "enabled": false, "scope": "builtin" }),
        ))
        .await
        .unwrap();
    assert_eq!(disabled.status(), StatusCode::OK);
    let after = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/skills?cwd="))
            .await
            .unwrap(),
    )
    .await;
    let builtin = after["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "port-service-enum")
        .unwrap();
    assert_eq!(builtin["enabled"], false, "停用状态应持久化到资源列表");
    let edit_builtin = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/skills/port-service-enum",
            json!({ "content": "x", "scope": "builtin" }),
        ))
        .await
        .unwrap();
    assert_eq!(edit_builtin.status(), StatusCode::BAD_REQUEST, "内置技能不可修改");

    // 5. approver 状态 + 模型自定义计价字段往返
    let approver = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/approvals/approver"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(approver["approver_bound"], false);
    assert_eq!(approver["auto_enabled"], true, "默认开启模型自动审批（需显式绑定 approver）");
    let profile = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "priced",
                "protocol": "openai",
                "base_url": "https://api.example.com/v1",
                "model": "deepseek-chat",
                "context_window": 128000,
                "model_max_context": 128000,
                "caps": { "cache": "automatic" },
                "pricing": {
                    "currency": "USD",
                    "input_cache_miss": 0.27,
                    "input_cache_hit": 0.07,
                    "cache_write": 0.27,
                    "output": 1.1
                }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(profile.status(), StatusCode::CREATED, "{}", body_text(profile).await);
    let profiles = body_json(
        harness
            .app
            .clone()
            .oneshot(get("/api/model-profiles"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(profiles["profiles"][0]["pricing"]["input_cache_hit"], 0.07);
    assert_eq!(profiles["profiles"][0]["pricing"]["output"], 1.1);
}

#[tokio::test]
async fn evidence_files_live_under_workspace_session_directory() {
    let harness = harness();
    let root = harness._dir.path().join("evidence-ws");
    std::fs::create_dir_all(&root).unwrap();
    let root_text = wc_server::workspaces::normalize_dir_text(&root.to_string_lossy());
    let workspace = harness
        .state
        .store
        .create_workspace(wc_store::NewWorkspace {
            name: "evidence-ws".into(),
            root_path: root_text,
            description: None,
        })
        .await
        .unwrap();
    let session = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({ "title": "ev", "workspace_id": workspace.id }),
        ))
        .await
        .unwrap();
    assert_eq!(session.status(), StatusCode::CREATED);
    let session_id = body_json(session).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let dir = wc_server::workspaces::evidence_dir_for_session(
        &harness.state.store,
        &session_id,
        &harness.state.paths.evidence_dir,
    )
    .await;
    let output_dir = wc_server::workspaces::session_output_dir(&harness.state.store, &session_id)
        .await
        .expect("应能解析会话时间产物目录");
    assert_eq!(dir, output_dir.join("evidence"), "证据目录应在时间产物目录的 evidence/ 下");
    assert!(dir.starts_with(&root), "证据目录必须在工作空间根目录内");

    let row = harness
        .state
        .store
        .write_evidence(
            &dir,
            wc_store::NewEvidence {
                node_key: None,
                session_id: session_id.clone(),
                run_id: None,
                tool_call_id: None,
                kind: "tool_output".into(),
                bytes: b"workspace evidence body".to_vec(),
                mime: Some("text/plain".into()),
                meta_json: None,
            },
        )
        .await
        .unwrap();
    assert!(std::path::Path::new(&row.path).is_file(), "row.path 应指向实际文件: {}", row.path);
    assert!(
        row.path.contains("/sessions/") && row.path.contains("/evidence/"),
        "证据物理路径应在工作空间时间产物目录的 evidence/ 下: {}",
        row.path
    );
    let raw = harness
        .app
        .clone()
        .oneshot(get(&format!("/api/evidence/{}/raw", row.id)))
        .await
        .unwrap();
    assert_eq!(raw.status(), StatusCode::OK);
    assert_eq!(body_text(raw).await, "workspace evidence body");
}


#[tokio::test]
async fn cidr_asset_matches_target_ip_scope_and_upsert_reuses_network_asset() {
    use wc_tools::ToolEnv;

    let h = harness();
    let sid = "s_cidr_asset";
    h.state
        .store
        .create_session(sid, Some("网段资产"), None)
        .await
        .unwrap();
    // 目标范围只选了一个目标主机 192.168.1.16（不是整段字面）
    let env = wc_server::tool_env::ServerToolEnv::new(
        h.state.clone(),
        sid.to_string(),
        Default::default(),
        r#"["192.168.1.16"]"#.to_string(),
        Arc::new(std::sync::RwLock::new(wc_tools::TargetScope::empty())),
        h.state.rate_limiter.clone(),
    );

    // 登记网段资产（掩码模式）
    let upsert = env
        .invoke(
            "asset_upsert",
            json!({"assets": [{"kind": "ip", "value": "192.168.1.0/24", "label": "内网段"}]}),
        )
        .await
        .unwrap();
    let cidr_id = upsert["results"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(upsert["results"][0]["value"], "192.168.1.0/24");

    // 规划上下文：目标范围只含 192.168.1.16，网段资产仍应命中（不再要求新增 192.168.1.16 资产）
    let ctx = env.invoke("plan_context", json!({})).await.unwrap();
    let assets = ctx["assets"].as_array().unwrap();
    assert_eq!(assets.len(), 1, "网段资产应命目标范围: {ctx}");
    assert_eq!(assets[0]["id"], cidr_id);

    // 资产查询按目标 IP 命中覆盖它的网段资产
    let query = env
        .invoke("asset_query", json!({"q": "ip:192.168.1.16"}))
        .await
        .unwrap();
    assert_eq!(query["count"], 1, "{query}");
    assert_eq!(query["assets"][0]["id"], cidr_id);
    let outside = env
        .invoke("asset_query", json!({"q": "ip:192.168.2.16"}))
        .await
        .unwrap();
    assert_eq!(outside["count"], 0, "{outside}");

    // P1-8：单 IP 与网段各自独立资产行（用 covers 关系表达包含），不再复用网段行
    let single = env
        .invoke(
            "asset_upsert",
            json!({"assets": [{"kind": "ip", "value": "192.168.1.16"}]}),
        )
        .await
        .unwrap();
    let single_id = single["results"][0]["id"].as_str().unwrap().to_string();
    assert_ne!(single_id, cidr_id, "单 IP 应独立成行: {single}");
    assert_eq!(single["results"][0]["value"], "192.168.1.16");
    assert!(
        single["results"][0].get("matched_cidr").is_none(),
        "不再返回 matched_cidr 复用标记: {single}"
    );
    let all_ip = h.state.store.list_assets(Some("ip"), 0).await.unwrap();
    assert_eq!(all_ip.len(), 2, "网段 + 单 IP 共两行");

    // 事实可锚定到任一资产
    let fact = env
        .invoke(
            "fact_record",
            json!({"content": "192.168.1.16 开放 80", "asset_ids": [cidr_id, single_id]}),
        )
        .await
        .unwrap();
    assert_eq!(fact["asset_ids"].as_array().unwrap().len(), 2);

    // 资产库 HTTP 搜索能查到单 IP 资产
    let listed = body_json(
        h.app
            .clone()
            .oneshot(get("/api/assets?q=192.168.1.16"))
            .await
            .unwrap(),
    )
    .await;
    assert!(
        listed["assets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == single_id.as_str()),
        "{listed}"
    );
}

#[tokio::test]
async fn finding_creation_auto_reviews_with_approver_and_applies_threshold_rules() {
    use std::sync::Mutex;

    let harness = harness();
    let verdict = Arc::new(Mutex::new(json!({
        "conclusion": "supports",
        "reason": "证据包含开放 80 端口的原始输出",
        "confidence": 0.95,
        "evidence_refs": []
    })));
    let approver_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let app_state_holder = (verdict.clone(), approver_requests.clone());
    let mock_app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(request): axum::Json<Value>| {
            let (verdict, sink) = app_state_holder.clone();
            async move {
                sink.lock().unwrap().push(request);
                let text = verdict.lock().unwrap().to_string();
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    sse_text(&text),
                )
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });

    let created_profile = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/model-profiles",
            json!({
                "name": "approver-mock",
                "protocol": "openai",
                "preset": "llama_cpp",
                "base_url": format!("http://{addr}/v1"),
                "model": "approver-model",
                "context_window": 32768,
                "model_max_context": 32768,
                "caps": { "cache": "automatic" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        created_profile.status(),
        StatusCode::CREATED,
        "{}",
        body_text(created_profile).await
    );
    let bound = harness
        .app
        .clone()
        .oneshot(put_json(
            &harness,
            "/api/roles",
            json!({ "bindings": [
                { "role": "approver", "profile": "approver-mock", "fallbacks": [] }
            ] }),
        ))
        .await
        .unwrap();
    assert_eq!(bound.status(), StatusCode::OK, "{}", body_text(bound).await);

    let workdir = harness.state.paths.home.join("work-finding");
    std::fs::create_dir_all(&workdir).unwrap();
    let created_session = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            "/api/sessions",
            json!({
                "title": "finding-auto",
                "workspace_id": bind_workspace_for_test(&harness, &workdir).await,
            }),
        ))
        .await
        .unwrap();
    let session_id = body_json(created_session).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 预置一条真实落盘的工具输出证据（创建 finding 时不传 evidence_ids，验证自动关联）。
    let evidence_dir = workdir.join("evidence-test");
    std::fs::create_dir_all(&evidence_dir).unwrap();
    let evidence = harness
        .state
        .store
        .write_evidence(
            &evidence_dir,
            wc_store::NewEvidence {
                node_key: None,
                session_id: session_id.clone(),
                run_id: Some("r_finding_auto".to_string()),
                tool_call_id: None,
                kind: "tool_output".to_string(),
                bytes: b"192.168.1.16 port scan: 80/tcp open http nginx".to_vec(),
                mime: Some("text/plain".to_string()),
                meta_json: Some(json!({"tool_name": "port_scan"}).to_string()),
            },
        )
        .await
        .unwrap();

    // 1) supports + 有效证据引用 → 自动 verified（verified_by=approver），提示含证据正文节选。
    *verdict.lock().unwrap() = json!({
        "conclusion": "supports",
        "reason": "证据包含开放 80 端口的原始输出",
        "confidence": 0.95,
        "evidence_refs": [evidence.id]
    });
    let created = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/findings"),
            json!({
                "content": "192.168.1.16 80/tcp 开放 HTTP 服务",
                "evidence_ids": [evidence.id]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED, "{}", body_text(created).await);
    let finding1 = body_json(created).await["finding"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut review1 = None;
    for _ in 0..100 {
        let current = harness
            .state
            .store
            .get_finding_review(&finding1)
            .await
            .unwrap();
        if current
            .as_ref()
            .is_some_and(|r| r.verification_status == "verified")
        {
            review1 = current;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let review1 = review1.expect("supports + 有效证据引用应自动将 finding 标为 verified");
    assert_eq!(review1.verified_by.as_deref(), Some("approver"), "{review1:?}");
    assert!(review1.evidence_ids.contains(&evidence.id), "finding 应绑定显式证据: {review1:?}");
    {
        let reqs = approver_requests.lock().unwrap();
        assert!(!reqs.is_empty(), "approver 应被自动调用");
        let prompt = reqs[0]["messages"][1]["content"].as_str().unwrap_or("");
        assert!(prompt.contains("80/tcp open http"), "审核提示必须带证据正文节选: {prompt}");
    }

    // 白板接口返回最新 model_verdict，供前端直接展示。
    let board = body_json(
        harness
            .app
            .clone()
            .oneshot(get(&format!("/api/sessions/{session_id}/board")))
            .await
            .unwrap(),
    )
    .await;
    let f1_board = board["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == json!(finding1))
        .expect("白板应包含该 finding");
    assert_eq!(f1_board["model_verdict"]["conclusion"], "supports", "{f1_board}");
    assert_eq!(f1_board["model_verdict"]["effective"], "supports", "{f1_board}");

    // 2) contradicts → 保持 unverified，写中文备注，不自动标 false_positive。
    *verdict.lock().unwrap() = json!({
        "conclusion": "contradicts", "reason": "证据未覆盖该端口结论", "confidence": 0.9, "evidence_refs": []
    });
    let created2 = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/findings"),
            json!({"content": "443 端口存在弱口令"}),
        ))
        .await
        .unwrap();
    let finding2 = body_json(created2).await["finding"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut rejected_note = false;
    for _ in 0..100 {
        if let Some(review) = harness.state.store.get_finding_review(&finding2).await.unwrap()
            && review
                .verification_note
                .as_deref()
                .unwrap_or("")
                .contains("证据不支持该结论")
        {
            assert_eq!(review.verification_status, "unverified", "{review:?}");
            assert_ne!(review.verification_status, "false_positive");
            rejected_note = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(rejected_note, "contradicts 应写入中文备注并保持 unverified");

    // 3) supports 但无有效证据引用 → 降级 insufficient，写备注待人工，不改验证状态。
    *verdict.lock().unwrap() = json!({
        "conclusion": "supports", "reason": "证据相关性一般", "confidence": 0.6, "evidence_refs": []
    });
    let created3 = harness
        .app
        .clone()
        .oneshot(post_json(
            &harness,
            &format!("/api/sessions/{session_id}/findings"),
            json!({"content": "可能存在目录遍历"}),
        ))
        .await
        .unwrap();
    let finding3 = body_json(created3).await["finding"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut low_seen = false;
    for _ in 0..100 {
        let board = body_json(
            harness
                .app
                .clone()
                .oneshot(get(&format!("/api/sessions/{session_id}/board")))
                .await
                .unwrap(),
        )
        .await;
        let seen = board["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == json!(finding3)
                && f["model_verdict"]["conclusion"] == "supports"
                && f["model_verdict"]["effective"] == "insufficient");
        if seen {
            low_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(low_seen, "无效引用的 supports 应降级 insufficient 并写入审计");
    let review3 = harness
        .state
        .store
        .get_finding_review(&finding3)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(review3.verification_status, "unverified");
}
