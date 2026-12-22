//! 由 `api.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// 解析请求里的 cwd（缺省用会话 cwd；都没有则只看全局）。
/// 解析请求里的 cwd：给了就必须是已存在的目录（不再静默当没传）。
pub(crate) fn prompts_cwd(
    cwd: Option<&str>,
    session_cwd: Option<&str>,
) -> Result<Option<std::path::PathBuf>, HttpError> {
    let Some(text) = cwd
        .or(session_cwd)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    else {
        return Ok(None);
    };
    let path = std::path::PathBuf::from(text);
    if !path.is_dir() {
        return Err(validation(vec![FieldProblem::new(
            "cwd",
            format!("目录不存在: {text}"),
        )]));
    }
    Ok(Some(path))
}

/// `GET /api/skills?cwd=` 与 `GET /api/prompt-templates?cwd=` 共用实现。
async fn list_prompt_resources(
    state: &Arc<AppState>,
    query: &HashMap<String, String>,
    kind: &str,
) -> Result<Json<Value>, HttpError> {
    let settings = settings_map(state).await?;
    let skills_enabled = wc_core::settings::bool_or(
        settings.get("prompts.skills_enabled"),
        "prompts.skills_enabled",
    );
    let templates_enabled = wc_core::settings::bool_or(
        settings.get("prompts.templates_enabled"),
        "prompts.templates_enabled",
    );
    let cwd = prompts_cwd(
        query.get("cwd").map(String::as_str),
        query.get("session_id").map(String::as_str),
    )?;
    let resources: Vec<Value> = crate::prompts::list_all(
        &state.paths,
        cwd.as_deref(),
        skills_enabled,
        templates_enabled,
    )
    .into_iter()
    .filter(|resource| resource.kind == kind)
    .map(|resource| {
        json!({
            "name": resource.name,
            "kind": resource.kind,
            "description": resource.description,
            "source": resource.source,
            "path": resource.path,
            "active": resource.active,
            "trusted": resource.trusted,
        })
    })
    .collect();
    Ok(Json(json!({
        "resources": resources,
        "cwd_trusted": cwd
            .as_deref()
            .map(|dir| crate::trust::is_project_trusted(&state.paths, dir)),
    })))
}

/// `GET /api/skills?cwd=`
pub async fn list_skills(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    list_prompt_resources(&state, &query, "skill").await
}

/// `GET /api/prompt-templates?cwd=`
pub async fn list_prompt_templates(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    list_prompt_resources(&state, &query, "template").await
}

/// `POST /api/skills` 与 `POST /api/prompt-templates` 的请求体。
#[derive(Debug, Deserialize)]
pub struct SavePromptBody {
    pub name: String,
    pub content: String,
    /// `global`（默认）/ `project`
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

async fn save_prompt_resource(
    state: &Arc<AppState>,
    kind: &str,
    body: SavePromptBody,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let scope = body.scope.as_deref().unwrap_or("global");
    let cwd = prompts_cwd(body.cwd.as_deref(), None)?;
    let path = crate::prompts::save_resource(
        &state.paths,
        cwd.as_deref(),
        kind,
        scope,
        &body.name,
        &body.content,
    )
    .map_err(|message| {
        validation(vec![FieldProblem::new(
            if message.contains("内容") {
                "content"
            } else {
                "name"
            },
            message,
        )])
    })?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "saved": true, "path": path.to_string_lossy() })),
    ))
}

/// `POST /api/skills`
pub async fn save_skill(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SavePromptBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    save_prompt_resource(&state, "skill", body).await
}

/// `POST /api/prompt-templates`
pub async fn save_prompt_template(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SavePromptBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    save_prompt_resource(&state, "template", body).await
}

async fn delete_prompt_resource(
    state: &Arc<AppState>,
    path_name: &str,
    query: &HashMap<String, String>,
    kind: &str,
) -> Result<Json<Value>, HttpError> {
    let scope = query.get("scope").map(String::as_str).unwrap_or("global");
    let cwd = prompts_cwd(query.get("cwd").map(String::as_str), None)?;
    let removed =
        crate::prompts::delete_resource(&state.paths, cwd.as_deref(), kind, scope, path_name)
            .map_err(|message| HttpError::new(ErrorCode::Validation, message))?;
    if !removed {
        return Err(HttpError::new(
            ErrorCode::NotFound,
            format!("提示资源不存在: {path_name}"),
        ));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// `DELETE /api/skills/{name}?scope=&cwd=`
pub async fn delete_skill(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    delete_prompt_resource(&state, &name, &query, "skill").await
}

/// `DELETE /api/prompt-templates/{name}?scope=&cwd=`
pub async fn delete_prompt_template(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    delete_prompt_resource(&state, &name, &query, "template").await
}
// ---------------------------------------------------------------- 附件（§5.7）与日志尾部

/// 附件大小上限（10 MiB）。
pub const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
/// 附件 mime 白名单。
pub const ATTACHMENT_MIMES: [&str; 8] = [
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "text/plain",
    "text/markdown",
    "application/json",
    "application/pdf",
];

/// `POST /api/sessions/{id}/attachments?name=&mime=`：上传附件（原始字节体）。
///
/// 偏差记录：计划写 `multipart/form-data`；这里用「原始字节体 + query 里的 name/mime」，
/// 避免为 multipart 引入新依赖（前端直接 `fetch(url, {body: file})` 即可）。
pub async fn upload_attachment(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    if state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .is_none()
    {
        return Err(session_not_found(&session_id));
    }
    if body.is_empty() {
        return Err(validation(vec![FieldProblem::new("file", "附件内容为空")]));
    }
    if body.len() > MAX_ATTACHMENT_BYTES {
        return Err(validation(vec![FieldProblem::new(
            "file",
            format!("附件不能超过 10 MiB（当前 {} 字节）", body.len()),
        )]));
    }
    let mime = query
        .get("mime")
        .cloned()
        .or_else(|| {
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(|text| text.split(';').next().unwrap_or("").trim().to_string())
        })
        .unwrap_or_else(|| "application/octet-stream".to_string())
        .to_ascii_lowercase();
    if !ATTACHMENT_MIMES.contains(&mime.as_str()) {
        return Err(validation(vec![FieldProblem::new(
            "mime",
            format!("不支持的附件类型: {mime}（允许图片 / 文本 / JSON / PDF）"),
        )]));
    }
    let name = query
        .get("name")
        .map(|name| sanitize_attachment_name(name))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "file".to_string());

    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(&body);
    let sha256 = hex::encode(hasher.finalize());
    let file_path = state.paths.files_dir.join(&sha256);
    if !file_path.exists() {
        if let Err(error) = std::fs::create_dir_all(&state.paths.files_dir) {
            return Err(HttpError::new(
                ErrorCode::HomeNotWritable,
                format!("创建附件目录失败: {error}"),
            ));
        }
        let temp = state.paths.files_dir.join(format!("{sha256}.tmp"));
        if let Err(error) =
            std::fs::write(&temp, &body).and_then(|_| std::fs::rename(&temp, &file_path))
        {
            let _ = std::fs::remove_file(&temp);
            return Err(HttpError::new(
                ErrorCode::HomeNotWritable,
                format!("写入附件失败: {error}"),
            ));
        }
    }
    let row = state
        .store
        .insert_attachment(wc_store::NewAttachment {
            id: wc_core::ids::new_id("att"),
            session_id,
            sha256: sha256.clone(),
            bytes: body.len() as i64,
            mime: mime.clone(),
            name: name.clone(),
        })
        .await
        .map_err(HttpError::from)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "attachment_id": row.id,
            "sha256": sha256,
            "bytes": row.bytes,
            "mime": mime,
            "name": name,
        })),
    ))
}

fn sanitize_attachment_name(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>();
    base.chars().take(120).collect()
}

/// `GET /api/sessions/{id}/attachments`：列出会话的附件。
pub async fn list_attachments(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    if state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .is_none()
    {
        return Err(session_not_found(&session_id));
    }
    let rows = state
        .store
        .list_attachments(&session_id)
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({ "attachments": rows })))
}

/// `GET /api/attachments/{id}/raw`：读附件原件（带 mime 与 inline 文件名）。
pub async fn attachment_raw(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Response, HttpError> {
    let row = state
        .store
        .get_attachment(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, format!("附件不存在: {id}")))?;
    let bytes = std::fs::read(state.paths.files_dir.join(&row.sha256))
        .map_err(|_| HttpError::new(ErrorCode::NotFound, format!("附件文件缺失: {id}")))?;
    let mut response = (StatusCode::OK, bytes).into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&row.mime) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    let ascii_name: String = row
        .name
        .chars()
        .map(|ch| {
            if ch.is_ascii_graphic() && ch != '"' && ch != '\\' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let filename = if ascii_name.trim_matches('_').is_empty() {
        "attachment".to_string()
    } else {
        ascii_name
    };
    if let Ok(value) = HeaderValue::from_str(&format!("inline; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

// ---------------------------------------------------------------- 本地路径浏览 / CLI-tool 自动探测（工具页辅助）
