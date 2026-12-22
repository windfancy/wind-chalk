//! 由 `api.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// `GET /api/auth/me`：本地单用户身份 + CSRF token（前端启动时拿一次）。
pub async fn auth_me(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<AuthUser>,
) -> Result<Json<Value>, HttpError> {
    let user_count = state.store.user_count().await.unwrap_or(0);
    let auth_required = state.auth_required();
    let needs_setup = auth_required && user_count == 0;
    Ok(Json(json!({
        "user": if user.authenticated {
            json!({ "name": user.name, "role": "admin" })
        } else {
            Value::Null
        },
        "authenticated": user.authenticated,
        "via": user.via,
        "auth": state.auth_mode.as_str(),
        "auth_required": auth_required,
        "needs_setup": needs_setup,
        "csrfToken": state.csrf_token,
        "loopback": state.bound_to_loopback(),
    })))
}

/// 用户名规则：3–32 位，字母数字与 `_ . -`。
fn validate_username(raw: &str) -> Result<String, HttpError> {
    let username = raw.trim();
    let valid = (3..=32).contains(&username.len())
        && username
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'));
    if !valid {
        return Err(validation(vec![FieldProblem::new(
            "username",
            "用户名需 3–32 位，只允许字母、数字与 _ . -",
        )]));
    }
    Ok(username.to_string())
}

/// 口令规则：至少 10 位。
fn validate_password(password: &str) -> Result<(), HttpError> {
    if password.chars().count() < 10 {
        return Err(validation(vec![FieldProblem::new(
            "password",
            "口令至少 10 位",
        )]));
    }
    Ok(())
}

/// 签发一条 Web 会话，返回 `Set-Cookie` 值。
/// 是否应该给 cookie 加 `Secure`：仅当配置了 `trusted_proxies` 且反代声明 `X-Forwarded-Proto: https`。
fn wants_secure_cookie(state: &AppState, headers: &HeaderMap) -> bool {
    state.trust_forwarded_proto
        && headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("https"))
}

async fn issue_session(
    state: &Arc<AppState>,
    user_id: i64,
    secure: bool,
) -> Result<String, HttpError> {
    let now = wc_core::clock::now_ms();
    let _ = state
        .store
        .purge_expired_web_sessions(&wc_core::clock::format_ms(now))
        .await;
    let token = crate::auth::random_token(32)
        .map_err(|message| HttpError::new(ErrorCode::Internal, message))?;
    let hash = crate::auth::token_hash(&token);
    let expires = wc_core::clock::format_ms(crate::auth::session_expiry_ms(now));
    state
        .store
        .create_web_session(&hash, user_id, &expires)
        .await?;
    Ok(crate::auth::session_cookie(
        &token,
        crate::auth::SESSION_TTL_DAYS * 24 * 3600,
        secure,
    ))
}

fn with_cookie(mut response: Response, cookie: &str) -> Response {
    match HeaderValue::from_str(cookie) {
        Ok(value) => {
            response.headers_mut().insert(header::SET_COOKIE, value);
            response
        }
        Err(_) => response,
    }
}

/// `POST /api/setup` 的请求体。
#[derive(Debug, Deserialize)]
pub struct SetupBody {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub setup_token: String,
}

/// `POST /api/setup`：首次创建管理员（需登录模式且尚无账户）。
///
/// 需要 `keys/setup-token` 里的一次性令牌（服务启动时生成并打印到控制台），
/// 防止「第一个访问者就成为管理员」。
pub async fn setup(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<SetupBody>,
) -> Result<Response, HttpError> {
    if !state.auth_required() {
        return Err(HttpError::new(
            ErrorCode::Forbidden,
            "当前为免登录模式（回环绑定且 auth=auto），不需要 setup",
        ));
    }
    if state.store.user_count().await? > 0 {
        return Err(HttpError::new(
            ErrorCode::SetupDone,
            "已存在管理员账户，请直接登录",
        ));
    }
    let Some(expected) = state.setup_token.clone() else {
        return Err(HttpError::new(
            ErrorCode::SetupRequired,
            "未找到一次性 setup token（看服务启动输出里打印的令牌）",
        ));
    };
    if !crate::auth::constant_time_eq(body.setup_token.trim(), &expected) {
        return Err(HttpError::new(
            ErrorCode::BadCredentials,
            "setup token 不正确",
        ));
    }
    let username = validate_username(&body.username)?;
    validate_password(&body.password)?;
    let hash = crate::auth::hash_password(&body.password)
        .map_err(|message| HttpError::new(ErrorCode::Internal, message))?;
    let user_id = state.store.create_user(&username, &hash).await?;
    // 消费掉一次性令牌
    let _ = std::fs::remove_file(&state.paths.setup_token);
    let cookie = issue_session(&state, user_id, wants_secure_cookie(&state, &headers)).await?;
    let response = (
        StatusCode::CREATED,
        Json(json!({
            "user": { "name": username, "role": "admin" },
            "csrfToken": state.csrf_token,
        })),
    )
        .into_response();
    Ok(with_cookie(response, &cookie))
}

/// `POST /api/auth/login` 的请求体。
#[derive(Debug, Deserialize)]
pub struct LoginBody {
    pub username: String,
    pub password: String,
}

/// `POST /api/auth/login`：口令登录（Argon2id 校验 + 失败限速 + 会话 cookie）。
pub async fn login(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Result<Response, HttpError> {
    let secure_cookie = wants_secure_cookie(&state, &headers);
    if !state.auth_required() {
        return Ok(Json(json!({
            "user": { "name": "local", "role": "admin" },
            "csrfToken": state.csrf_token,
        }))
        .into_response());
    }
    let username = body.username.trim().to_string();
    if let Err(retry_after) = state.login_limiter.check(&username) {
        let mut response = HttpError::new(
            ErrorCode::RateLimited,
            format!("登录失败次数过多，请 {retry_after} 秒后再试"),
        )
        .into_response();
        if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return Ok(response);
    }
    let user = state.store.find_user(&username).await?;
    // 用户不存在也跑一次 Argon2id 校验：避免通过响应耗时枚举用户名。
    if user.is_none() {
        let password = body.password.clone();
        let _ = tokio::task::spawn_blocking(move || crate::auth::dummy_verify(&password)).await;
    }
    let matched = user
        .as_ref()
        .is_some_and(|record| crate::auth::verify_password(&record.password_hash, &body.password));
    let Some(user) = user.filter(|_| matched) else {
        state.login_limiter.record_failure(&username);
        tracing::warn!(user = %username, "auth.login.failed");
        return Err(HttpError::new(
            ErrorCode::BadCredentials,
            "用户名或密码错误",
        ));
    };
    state.login_limiter.clear(&username);
    let cookie = issue_session(&state, user.id, secure_cookie).await?;
    let response = Json(json!({
        "user": { "name": user.username, "role": "admin" },
        "csrfToken": state.csrf_token,
    }))
    .into_response();
    Ok(with_cookie(response, &cookie))
}

/// `POST /api/auth/logout`：删会话 + 清 cookie。
pub async fn logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, HttpError> {
    if let Some(cookie) = headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        && let Some(token) = crate::auth::cookie_value(cookie, crate::auth::SESSION_COOKIE)
    {
        let _ = state
            .store
            .delete_web_session(&crate::auth::token_hash(&token))
            .await;
        tracing::info!("auth.logout");
    }
    let response = Json(json!({ "loggedOut": true })).into_response();
    let secure = wants_secure_cookie(&state, &headers);
    Ok(with_cookie(
        response,
        &crate::auth::clear_session_cookie(secure),
    ))
}

/// `POST /api/auth/password` 的请求体。
#[derive(Debug, Deserialize)]
pub struct ChangePasswordBody {
    pub current_password: String,
    pub new_password: String,
}

/// `POST /api/auth/password`：改口令（需已登录；成功后旧会话全部失效，当前会话换新 cookie）。
pub async fn change_password(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<AuthUser>,
    headers: HeaderMap,
    Json(body): Json<ChangePasswordBody>,
) -> Result<Response, HttpError> {
    if !state.auth_required() {
        return Err(HttpError::new(
            ErrorCode::Forbidden,
            "免登录模式没有本地口令可改（非回环绑定或 auth=required 才有账户）",
        ));
    }
    if !user.authenticated || user.via != "session" {
        return Err(HttpError::new(
            ErrorCode::Unauthorized,
            "改口令需要用会话 cookie 登录后操作",
        ));
    }
    validate_password(&body.new_password)?;
    let record = state
        .store
        .find_user(&user.name)
        .await?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "账户不存在"))?;
    if !crate::auth::verify_password(&record.password_hash, &body.current_password) {
        tracing::warn!(user = %user.name, "auth.password.failed");
        return Err(HttpError::new(ErrorCode::BadCredentials, "当前口令不正确"));
    }
    let hash = crate::auth::hash_password(&body.new_password)
        .map_err(|message| HttpError::new(ErrorCode::Internal, message))?;
    state.store.update_user_password(&user.name, &hash).await?;
    state.store.delete_user_web_sessions(record.id).await?;
    let cookie = issue_session(&state, record.id, wants_secure_cookie(&state, &headers)).await?;
    tracing::info!(user = %user.name, "auth.password.changed");
    let response = Json(json!({ "changed": true })).into_response();
    Ok(with_cookie(response, &cookie))
}

// ---------------------------------------------------------------- 会话
