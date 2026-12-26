//! 工作空间绑定 API（0.3.4）：
//! - `GET /api/workspaces`
//! - `POST /api/workspaces`（绑定实体文件夹 → 自动信任 + 生成 AGENTS.md）
//! - `PATCH /api/workspaces/{id}` / `DELETE /api/workspaces/{id}`
//! - `PUT /api/sessions/{id}/workspace`（会话绑定/解绑工作空间）

use super::*;

fn workspace_view(state: &AppState, row: wc_store::WorkspaceRow) -> Value {
    let root = std::path::Path::new(&row.root_path);
    let trusted = crate::trust::is_project_trusted(&state.paths, root);
    let has_agents = root.join("AGENTS.md").is_file();
    let sessions_dir = root.join("sessions");
    json!({
        "id": row.id,
        "name": row.name,
        "root_path": row.root_path,
        "description": row.description,
        "created_at": row.created_at,
        "updated_at": row.updated_at,
        "exists": root.is_dir(),
        "trusted": trusted,
        "has_agents_md": has_agents,
        "sessions_dir_exists": sessions_dir.is_dir(),
    })
}

/// `GET /api/workspaces`：列出已绑定工作空间（带目录存在/信任/AGENTS.md 状态）。
pub async fn list_workspaces(State(state): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    let rows = state.store.list_workspaces().await.map_err(HttpError::from)?;
    let workspaces: Vec<Value> = rows
        .into_iter()
        .map(|row| workspace_view(&state, row))
        .collect();
    Ok(Json(json!({ "workspaces": workspaces })))
}

/// `POST /api/workspaces` 请求体。
#[derive(Debug, Deserialize)]
pub struct CreateWorkspaceBody {
    pub name: String,
    pub root_path: String,
    #[serde(default)]
    pub description: Option<String>,
}

/// 规范化目录文本（存在才允许绑定）。
fn validate_dir(text: &str, field: &str) -> Result<String, HttpError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(validation(vec![FieldProblem::new(field, "目录不能为空")]));
    }
    let path = std::path::Path::new(trimmed);
    if !path.is_dir() {
        return Err(validation(vec![FieldProblem::new(
            field,
            format!("目录不存在: {trimmed}"),
        )]));
    }
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    Ok(crate::workspaces::normalize_dir_text(&canonical.to_string_lossy()))
}

/// `POST /api/workspaces`：绑定实体文件夹；自动信任目录并生成 `AGENTS.md`。
pub async fn create_workspace(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateWorkspaceBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return Err(validation(vec![FieldProblem::new("name", "名称不能为空")]));
    }
    let root_path = validate_dir(&body.root_path, "root_path")?;
    let description = body
        .description
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let row = state
        .store
        .create_workspace(wc_store::NewWorkspace {
            name,
            root_path: root_path.clone(),
            description,
        })
        .await
        .map_err(|error| {
            let text = error.to_string();
            if text.contains("UNIQUE") {
                validation(vec![FieldProblem::new(
                    "name",
                    "已存在同名工作空间或相同目录绑定",
                )])
            } else {
                HttpError::from(error)
            }
        })?;
    let root = std::path::Path::new(&row.root_path);
    // 绑定即自动信任目录（项目级配置按内容摘要信任，后续内容改动会再次失效）。
    let trust_error = crate::trust::approve(&state.paths, root).err();
    let agents_error = crate::workspaces::ensure_agents_md(root, &row).err();
    let _ = crate::workspaces::ensure_sessions_root(root);
    let mut view = workspace_view(&state, row);
    if let Some(error) = trust_error {
        view["trust_error"] = json!(error);
    }
    if let Some(error) = agents_error {
        view["agents_error"] = json!(error);
    }
    Ok((StatusCode::CREATED, Json(json!({ "workspace": view }))))
}

/// `PATCH /api/workspaces/{id}` 请求体（根目录不可改，避免已有会话目录漂移）。
#[derive(Debug, Deserialize)]
pub struct UpdateWorkspaceBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// 重新执行信任 / 重新生成 AGENTS.md。
    #[serde(default)]
    pub refresh: bool,
}

pub async fn update_workspace(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(body): Json<UpdateWorkspaceBody>,
) -> Result<Json<Value>, HttpError> {
    let current = state
        .store
        .get_workspace(id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, format!("工作空间不存在: {id}")))?;
    let name = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| current.name.clone());
    let description = match body.description {
        Some(text) => Some(text.trim().to_string()).filter(|text| !text.is_empty()),
        None => current.description.clone(),
    };
    let row = state
        .store
        .update_workspace(id, &name, description.as_deref())
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, format!("工作空间不存在: {id}")))?;
    let root = std::path::Path::new(&row.root_path);
    if root.is_dir() {
        let _ = crate::trust::approve(&state.paths, root);
        let _ = crate::workspaces::ensure_agents_md(root, &row);
    }
    Ok(Json(json!({ "workspace": workspace_view(&state, row) })))
}

/// `DELETE /api/workspaces/{id}`：解绑（不删实体目录；会话 `workspace_id` 置空）。
pub async fn delete_workspace(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, HttpError> {
    let deleted = state.store.delete_workspace(id).await.map_err(HttpError::from)?;
    if !deleted {
        return Err(HttpError::new(ErrorCode::NotFound, format!("工作空间不存在: {id}")));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// `PUT /api/sessions/{id}/workspace` 请求体。
#[derive(Debug, Deserialize)]
pub struct SessionWorkspaceBody {
    /// `null` = 解绑；`Some(id)` = 绑定到工作空间并把会话 cwd 设为工作空间根目录。
    pub workspace_id: Option<i64>,
}

/// `PUT /api/sessions/{id}/workspace`：会话绑定工作空间（自动信任 + AGENTS.md + 建会话目录）。
pub async fn set_session_workspace(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<SessionWorkspaceBody>,
) -> Result<Json<Value>, HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    match body.workspace_id {
        Some(workspace_id) => {
            let workspace = state
                .store
                .get_workspace(workspace_id)
                .await
                .map_err(HttpError::from)?
                .ok_or_else(|| {
                    HttpError::new(
                        ErrorCode::NotFound,
                        format!("工作空间不存在: {workspace_id}"),
                    )
                })?;
            let root = std::path::Path::new(&workspace.root_path);
            if !root.is_dir() {
                return Err(validation(vec![FieldProblem::new(
                    "workspace_id",
                    format!("工作空间目录不存在: {}", workspace.root_path),
                )]));
            }
            let _ = crate::trust::approve(&state.paths, root);
            let _ = crate::workspaces::ensure_agents_md(root, &workspace);
            state
                .store
                .set_session_workspace(&session.id, Some(workspace.id))
                .await
                .map_err(HttpError::from)?;
            state
                .store
                .update_session_cwd(&session.id, Some(&workspace.root_path))
                .await
                .map_err(HttpError::from)?;
            if let Some(dir) = crate::workspaces::session_output_dir(&state.store, &session.id).await {
                let _ = crate::workspaces::ensure_output_dirs(&dir);
            }
        }
        None => {
            state
                .store
                .set_session_workspace(&session.id, None)
                .await
                .map_err(HttpError::from)?;
        }
    }
    let updated = resolve_session(&state, &session_id).await?;
    Ok(Json(json!({ "session": session_view(&state, updated) })))
}
