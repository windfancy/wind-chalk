//! 路由装配与中间件链（§9.1 第 1 条顺序）：
//! `request_id` → `body_limit` → `host_allowlist` → `csrf_and_origin` → handler。
//!
//! M1 起来源守卫完整生效（免登录模式也要求同源 + CSRF token）。

use std::sync::Arc;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};

use wc_core::ErrorCode;

use crate::api;
use crate::auth::AuthUser;
use crate::error::HttpError;
use crate::routes;
use crate::state::AppState;

/// 默认 JSON 请求体上限（字节，§7.4）。
pub const DEFAULT_BODY_LIMIT: usize = 1024 * 1024;

/// 组装完整路由（含中间件与回退处理器）。
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/health", get(routes::health))
        .route("/api/version", get(routes::version))
        .route("/api/auth/me", get(api::auth_me))
        .route("/api/setup", post(api::setup))
        .route("/api/auth/login", post(api::login))
        .route("/api/auth/logout", post(api::logout))
        .route("/api/auth/password", post(api::change_password))
        .route(
            "/api/sessions",
            get(api::list_sessions).post(api::create_session),
        )
        .route(
            "/api/sessions/{id}",
            get(api::get_session)
                .patch(api::rename_session)
                .delete(api::delete_session),
        )
        .route(
            "/api/sessions/{id}/messages",
            get(api::session_messages).post(api::post_message),
        )
        .route("/api/sessions/{id}/archive", post(api::archive_session))
        .route("/api/sessions/{id}/unarchive", post(api::unarchive_session))
        .route(
            "/api/sessions/{id}/workspace",
            put(api::set_session_workspace),
        )
        .route(
            "/api/sessions/{id}/scope",
            get(api::get_session_scope)
                .put(api::put_session_scope)
                .delete(api::delete_session_scope),
        )
        .route("/api/approvals/history", get(api::list_approval_history))
        .route("/api/approvals/approver", get(api::get_approver_status))
        .route("/api/sessions/{id}/cancel", post(api::cancel_session))
        .route("/api/sessions/{id}/steer", post(api::steer_session))
        .route("/api/sessions/{id}/followup", post(api::followup_session))
        .route("/api/sessions/{id}/resume", post(api::resume_session))
        .route("/api/sessions/{id}/channel", get(api::session_channel))
        .route("/api/sessions/{id}/events", get(routes::session_events))
        .route("/api/runs/{id}", get(api::get_run))
        .route("/api/catalog/models", get(api::catalog_models))
        .route(
            "/api/sessions/{id}/roles",
            get(api::get_session_roles).put(api::put_session_roles),
        )
        .route("/api/sessions/{id}/compact", post(api::manual_compact))
        .route(
            "/api/model-profiles",
            get(api::list_profiles).post(api::create_profile),
        )
        .route(
            "/api/model-profiles/{id}",
            patch(api::update_profile).delete(api::delete_profile),
        )
        .route(
            "/api/model-profiles/{id}/cascade",
            delete(api::delete_profile_cascade),
        )
        .route("/api/model-profiles/{id}/test", post(api::test_profile))
        .route(
            "/api/model-profiles/{id}/activate",
            post(api::activate_profile).delete(api::deactivate_profile),
        )
        .route("/api/roles", get(api::list_roles).put(api::put_roles))
        .route(
            "/api/settings",
            get(api::get_settings).put(api::put_settings),
        )
        .route("/api/settings/export", get(api::export_settings))
        .route("/api/settings/import", post(api::import_settings))
        .route("/api/settings/reset", post(api::reset_settings))
        .route("/api/settings/presets", get(api::list_presets))
        .route("/api/settings/presets/{id}/apply", post(api::apply_preset))
        .route("/api/usage", get(api::get_usage))
        .route(
            "/api/notify/channels",
            get(crate::notify::list_notify_channels).post(crate::notify::create_notify_channel),
        )
        .route(
            "/api/notify/channels/{id}",
            patch(crate::notify::update_notify_channel)
                .delete(crate::notify::delete_notify_channel),
        )
        .route(
            "/api/notify/channels/{id}/test",
            post(crate::notify::test_notify_channel),
        )
        .route(
            "/api/notify/deliveries",
            get(crate::notify::list_notify_deliveries),
        )
        .route(
            "/api/custom-tools",
            get(crate::custom_tools::list_custom_tools).post(crate::custom_tools::save_custom_tool),
        )
        .route(
            "/api/custom-tools/{name}",
            delete(crate::custom_tools::delete_custom_tool),
        )
        .route(
            "/api/llm-records",
            get(crate::llm_records::list_llm_records)
                .delete(crate::llm_records::delete_llm_records),
        )
        .route(
            "/api/llm-records/{id}",
            get(crate::llm_records::get_llm_record),
        )
        .route(
            "/api/findings/{id}/verification",
            patch(api::update_finding_verification),
        )
        .route("/api/findings/{id}/retest", post(api::retest_finding))
        .route(
            "/api/findings/{id}/verifications",
            get(api::list_finding_verifications),
        )
        .route("/api/sessions/{id}/plan", get(crate::m3::session_plan))
        .route(
            "/api/evidence/{id}/model-verify",
            post(api::verify_evidence_with_model),
        )
        .route(
            "/api/findings/{id}/model-review",
            post(api::review_finding_with_model),
        )
        .route(
            "/api/sessions/{id}/exploration",
            get(crate::m3::session_exploration),
        )
        .route(
            "/api/assets",
            get(api::list_assets).post(api::create_asset),
        )
        .route(
            "/api/assets/{id}",
            patch(api::update_asset).delete(api::delete_asset),
        )
        .route("/api/assets/{id}/facts", post(api::add_asset_fact))
        .route(
            "/api/assets/{id}/facts/{fact_id}",
            delete(api::delete_asset_fact),
        )
        .route(
            "/api/asset-groups",
            get(api::list_asset_groups).post(api::create_asset_group),
        )
        .route(
            "/api/asset-groups/{id}",
            patch(api::update_asset_group).delete(api::delete_asset_group),
        )
        .route(
            "/api/asset-groups/{id}/members",
            put(api::set_asset_group_members),
        )
        .route(
            "/api/sessions/{id}/asset-groups",
            get(api::get_session_asset_groups).put(api::set_session_asset_groups),
        )
        .route(
            "/api/sessions/{id}/evidence",
            get(crate::m3::session_evidence),
        )
        .route(
            "/api/sessions/{id}/compactions",
            get(crate::m3::session_compactions),
        )
        .route("/api/sessions/{id}/export", post(crate::m3::export_session))
        .route(
            "/api/sessions/{id}/report",
            post(crate::report_api::regenerate_session_report),
        )
        .route("/api/asset-graph", get(crate::asset_graph::asset_graph))
        .route("/api/evidence/{id}/raw", get(crate::m3::evidence_raw))
        .route("/api/runs/{id}/replay", get(crate::m3::run_replay))
        .route("/api/exports/{name}", get(crate::m3::download_export))
        .route("/api/approvals", get(api::list_approvals))
        .route("/api/approvals/{id}/decide", post(api::decide_approval))
        .route("/api/trust", get(api::get_trust).put(api::put_trust))
        .route("/api/questions", get(api::list_questions))
        .route("/api/questions/{id}/answer", post(api::answer_question))
        .route(
            "/api/memory",
            get(api::list_memory).post(api::remember_memory),
        )
        .route("/api/memory/graph", get(api::memory_graph))
        .route("/api/memory/relate", post(api::relate_memory))
        .route("/api/memory/recalls", get(api::list_memory_recalls))
        .route("/api/memory/bulk", post(api::bulk_memory))
        .route(
            "/api/memory/{id}",
            patch(api::edit_memory).delete(api::delete_memory),
        )
        .route("/api/memory/{id}/accept", post(api::accept_memory))
        .route("/api/memory/{id}/reject", post(api::reject_memory))
        .route("/api/memory/{id}/move", post(api::move_memory))
        .route("/api/skills", get(api::list_skills).post(api::save_skill))
        .route(
            "/api/skills/{name}",
            get(api::get_skill)
                .put(api::update_skill)
                .delete(api::delete_skill),
        )
        .route("/api/skills/{name}/enabled", put(api::set_skill_enabled))
        .route(
            "/api/prompt-templates",
            get(api::list_prompt_templates).post(api::save_prompt_template),
        )
        .route(
            "/api/prompt-templates/{name}",
            get(api::get_prompt_template)
                .put(api::update_prompt_template)
                .delete(api::delete_prompt_template),
        )
        .route(
            "/api/prompt-templates/{name}/enabled",
            put(api::set_prompt_template_enabled),
        )
        .route(
            "/api/workspaces",
            get(api::list_workspaces).post(api::create_workspace),
        )
        .route(
            "/api/workspaces/{id}",
            patch(api::update_workspace).delete(api::delete_workspace),
        )
        .route("/api/logs", get(api::tail_logs))
        .route("/api/sessions/{id}/board", get(api::get_board))
        .route("/api/sessions/{id}/tasks", post(api::create_board_task))
        .route(
            "/api/sessions/{id}/findings",
            post(api::create_board_finding),
        )
        .route(
            "/api/sessions/{id}/subagents",
            post(crate::subagents::create_subagent),
        )
        .route(
            "/api/sessions/{id}/subagents/traces",
            get(crate::subagents::search_subagent_traces),
        )
        .route("/api/subagents/{id}", get(crate::subagents::get_subagent))
        .route(
            "/api/subagents/{id}/steer",
            post(crate::subagents::steer_subagent),
        )
        .route(
            "/api/subagents/{id}/cancel",
            post(crate::subagents::cancel_subagent),
        )
        .route(
            "/api/tasks/{id}",
            patch(api::update_board_task).delete(api::delete_board_task),
        )
        .route(
            "/api/cli-tools",
            get(api::list_cli_tools).post(api::save_cli_tool),
        )
        .route("/api/cli-tools/{name}", delete(api::delete_cli_tool))
        .route("/api/cli-tools/probe", post(api::probe_cli_tool))
        .route("/api/fs/list", get(api::list_fs))
        .route("/api/fs/pick", post(api::pick_path))
        .route("/api/db/migrate", post(api::migrate_db))
        .route("/api/mcp-servers", get(api::list_mcp_servers))
        .route("/api/tools", get(api::list_tools))
        .route("/api/tools/{name}", patch(api::patch_tool))
        .route("/api/attachments/{id}/raw", get(api::attachment_raw))
        .route("/api/channel/search", get(api::search_channel))
        .route(
            "/api/sessions/{id}/attachments",
            get(api::list_attachments)
                .post(api::upload_attachment)
                .layer(DefaultBodyLimit::max(api::MAX_ATTACHMENT_BYTES + 4096)),
        )
        .fallback(routes::static_or_404)
        .layer(DefaultBodyLimit::max(DEFAULT_BODY_LIMIT))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            csrf_and_origin,
        ))
        .layer(middleware::from_fn_with_state(state.clone(), auth_guard))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            host_allowlist,
        ))
        .layer(middleware::from_fn_with_state(state.clone(), request_id))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

/// 给每个请求打上 `X-Request-Id`，响应里回显，5xx 日志可用它对查。
async fn request_id(
    State(_state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let id = wc_core::ids::new_id("req");
    request.extensions_mut().insert(RequestId(id.clone()));
    let mut response = next.run(request).await;
    if let Ok(value) = HeaderValue::from_str(&id) {
        response.headers_mut().insert("x-request-id", value);
    }
    response
}

/// 请求 ID（请求扩展里可取）。
#[derive(Debug, Clone)]
pub struct RequestId(pub String);

/// `Host` 白名单（§9.1 A1）：浏览器一定带 `Host`；缺省只在回环绑定下放行。
async fn host_allowlist(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(|text| text.trim().to_ascii_lowercase());

    match host {
        Some(host) => {
            if state.allowed_hosts.iter().any(|allowed| allowed == &host) {
                next.run(request).await
            } else {
                reject_host(&host)
            }
        }
        // HTTP/1.0 或本机脚本可能不带 Host：回环绑定下放行，非回环一律拒。
        None if state.bound_to_loopback() => next.run(request).await,
        None => reject_host("<missing>"),
    }
}

fn reject_host(host: &str) -> Response {
    let error = HttpError::new(
        ErrorCode::Host,
        format!("Host 不在允许列表内: {host}（配置 server.allowed_hosts 后重启）"),
    );
    let mut response = error.into_response();
    *response.status_mut() = StatusCode::FORBIDDEN;
    response
}

/// 鉴权守卫（M4，§9.1）：
/// - 免登录模式（回环 + `auth=auto`）→ 注入本机管理员 `local`；
/// - 否则先看 `Authorization: Bearer <api-token>`，再看 `wc_session` cookie；
/// - 公开端点（`/api/health`、`/api/version`、`/api/auth/me`、`/api/auth/login`、`/api/setup`）与静态资源直接放行；
/// - 其余返回 401 `E_UNAUTHORIZED`。
async fn auth_guard(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Response {
    if !state.auth_required() {
        request.extensions_mut().insert(AuthUser::local());
        return next.run(request).await;
    }

    if let Some(token) = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.strip_prefix("Bearer "))
        .map(str::trim)
        && state.bearer_matches(token)
    {
        request.extensions_mut().insert(AuthUser {
            name: "api-token".to_string(),
            authenticated: true,
            via: "bearer",
        });
        return next.run(request).await;
    }

    if let Some(cookie) = request
        .headers()
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        && let Some(token) = crate::auth::cookie_value(cookie, crate::auth::SESSION_COOKIE)
    {
        let hash = crate::auth::token_hash(&token);
        let now = wc_core::clock::now_rfc3339();
        if let Ok(Some(user)) = state.store.web_session_user(&hash, &now).await {
            request.extensions_mut().insert(AuthUser {
                name: user.username,
                authenticated: true,
                via: "session",
            });
            return next.run(request).await;
        }
    }

    if auth_public(request.method(), request.uri().path()) {
        request.extensions_mut().insert(AuthUser::anonymous());
        return next.run(request).await;
    }

    HttpError::new(ErrorCode::Unauthorized, "需要登录（POST /api/auth/login）").into_response()
}

/// 需登录模式下也无需会话的路径。
fn auth_public(method: &Method, path: &str) -> bool {
    matches!(
        path,
        "/api/health" | "/api/version" | "/api/auth/me" | "/api/auth/login" | "/api/setup"
    ) || (!path.starts_with("/api/") && matches!(*method, Method::GET | Method::HEAD))
}

/// 来源校验 + CSRF（§9.1 A1，免登录模式同样生效）：
/// 1. `Authorization: Bearer <api-token>`（非浏览器路径）→ 免 CSRF；
/// 2. 带 `Origin` 必须同源；`Sec-Fetch-Site: cross-site` 直接拒；
/// 3. 非 GET/HEAD/OPTIONS 必须带正确的 `X-WC-CSRF`。
async fn csrf_and_origin(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let method = request.method().clone();
    if matches!(method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return next.run(request).await;
    }

    if let Some(token) = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.strip_prefix("Bearer "))
        .map(str::trim)
        && state.bearer_matches(token)
    {
        return next.run(request).await;
    }

    if let Some(origin) = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        && !origin_allowed(&state, origin)
    {
        return HttpError::new(
            ErrorCode::Origin,
            format!("Origin 不在同源白名单内: {origin}"),
        )
        .into_response();
    }

    if let Some(site) = request
        .headers()
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        && site.eq_ignore_ascii_case("cross-site")
    {
        return HttpError::new(
            ErrorCode::Origin,
            "跨站请求被拒绝（Sec-Fetch-Site: cross-site）",
        )
        .into_response();
    }

    let candidate = request
        .headers()
        .get("x-wc-csrf")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !state.csrf_matches(candidate) {
        return HttpError::new(
            ErrorCode::Csrf,
            "缺少或错误的 X-WC-CSRF（先 GET /api/auth/me 取 csrfToken）",
        )
        .into_response();
    }

    next.run(request).await
}

/// `Origin` 是否同源（`null` 一律拒）。
fn origin_allowed(state: &AppState, origin: &str) -> bool {
    if origin.eq_ignore_ascii_case("null") {
        return false;
    }
    let Some(host) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let host = host.trim_end_matches('/').to_ascii_lowercase();
    state.allowed_hosts.iter().any(|allowed| allowed == &host)
}

/// 安全响应头（§9.3）；CSP 与前端「不写内联脚本/样式」的约束配套。
async fn security_headers(request: Request, next: Next) -> Response {
    let is_api = request.uri().path().starts_with("/api/");
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    if is_api {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; img-src 'self' data:; connect-src 'self'; \
             script-src 'self'; style-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
        ),
    );
    response
}
