//! 资产组与会话授权 API（0.3.5）：
//!
//! - `GET  /api/asset-groups`：资产组列表（含成员资产 id）；
//! - `POST /api/asset-groups`：新建资产组；
//! - `PATCH /api/asset-groups/{id}`：改名/改说明；
//! - `DELETE /api/asset-groups/{id}`：删组（同步清理成员与会话绑定）；
//! - `PUT  /api/asset-groups/{id}/members`：全量替换组成员资产；
//! - `GET  /api/sessions/{id}/asset-groups`：查看会话绑定的资产组；
//! - `PUT  /api/sessions/{id}/asset-groups`：会话绑定/解绑资产组（授权来源）。
//!
//! 会话被授权的资产 = 绑定资产组的并集 ∪ 本会话通过 `asset_upsert` 新登记的资产。

use super::*;

fn group_view(group: &wc_store::AssetGroupRow) -> Value {
    json!({
        "id": group.id,
        "name": group.name,
        "description": group.description,
        "created_at": group.created_at,
        "updated_at": group.updated_at,
        "asset_ids": group.asset_ids,
        "asset_count": group.asset_ids.len(),
    })
}

fn group_not_found(id: &str) -> HttpError {
    HttpError(ApiError::new(
        ErrorCode::NotFound,
        format!("资产组不存在: {id}"),
    ))
}

/// `GET /api/asset-groups`
pub async fn list_asset_groups(State(state): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    let groups = state
        .store
        .list_asset_groups()
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({
        "count": groups.len(),
        "groups": groups.iter().map(group_view).collect::<Vec<_>>(),
    })))
}

/// `POST /api/asset-groups` 请求体。
#[derive(Debug, Deserialize)]
pub struct CreateAssetGroupBody {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

/// `POST /api/asset-groups`
pub async fn create_asset_group(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateAssetGroupBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let group = state
        .store
        .create_asset_group(wc_store::NewAssetGroup {
            name: body.name,
            description: body.description.unwrap_or_default(),
        })
        .await
        .map_err(store_validation)?;
    Ok((StatusCode::CREATED, Json(json!({ "group": group_view(&group) }))))
}

/// `PATCH /api/asset-groups/{id}` 请求体。
#[derive(Debug, Deserialize)]
pub struct UpdateAssetGroupBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// `PATCH /api/asset-groups/{id}`
pub async fn update_asset_group(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<UpdateAssetGroupBody>,
) -> Result<Json<Value>, HttpError> {
    if body.name.is_none() && body.description.is_none() {
        return Err(validation(vec![FieldProblem::new(
            "name",
            "至少提供 name 或 description 之一",
        )]));
    }
    let group = state
        .store
        .update_asset_group(&id, body.name, body.description)
        .await
        .map_err(store_validation)?
        .ok_or_else(|| group_not_found(&id))?;
    Ok(Json(json!({ "group": group_view(&group) })))
}

/// `DELETE /api/asset-groups/{id}`
pub async fn delete_asset_group(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let deleted = state
        .store
        .delete_asset_group(&id)
        .await
        .map_err(HttpError::from)?;
    if !deleted {
        return Err(group_not_found(&id));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// `PUT /api/asset-groups/{id}/members` 请求体。
#[derive(Debug, Deserialize)]
pub struct SetGroupMembersBody {
    #[serde(default)]
    pub asset_ids: Vec<String>,
}

/// `PUT /api/asset-groups/{id}/members`：全量替换组成员。
pub async fn set_asset_group_members(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<SetGroupMembersBody>,
) -> Result<Json<Value>, HttpError> {
    let group = state
        .store
        .set_asset_group_members(&id, &body.asset_ids)
        .await
        .map_err(store_validation)?
        .ok_or_else(|| group_not_found(&id))?;
    Ok(Json(json!({ "group": group_view(&group) })))
}

async fn session_groups_payload(
    state: &Arc<AppState>,
    session_id: &str,
) -> Result<Value, HttpError> {
    let group_ids = state
        .store
        .list_session_asset_group_ids(session_id)
        .await
        .map_err(HttpError::from)?;
    let all_groups = state
        .store
        .list_asset_groups()
        .await
        .map_err(HttpError::from)?;
    let groups: Vec<Value> = group_ids
        .iter()
        .filter_map(|id| all_groups.iter().find(|group| &group.id == id))
        .map(group_view)
        .collect();
    let authorized = state
        .store
        .list_session_assets(session_id, None, 10_000)
        .await
        .map_err(HttpError::from)?;
    Ok(json!({
        "session_id": session_id,
        "group_ids": group_ids,
        "groups": groups,
        "authorized_assets_count": authorized.len(),
    }))
}

/// `GET /api/sessions/{id}/asset-groups`：查看会话绑定的资产组与授权资产数。
pub async fn get_session_asset_groups(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    Ok(Json(session_groups_payload(&state, &session.id).await?))
}

/// `PUT /api/sessions/{id}/asset-groups` 请求体。
#[derive(Debug, Deserialize)]
pub struct SetSessionAssetGroupsBody {
    #[serde(default)]
    pub group_ids: Vec<String>,
}

/// `PUT /api/sessions/{id}/asset-groups`：全量替换会话绑定的资产组。
pub async fn set_session_asset_groups(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<SetSessionAssetGroupsBody>,
) -> Result<Json<Value>, HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    // 归档会话只读：不允许改绑定。
    ensure_not_archived(&session)?;
    state
        .store
        .set_session_asset_groups(&session.id, &body.group_ids)
        .await
        .map_err(store_validation)?;
    Ok(Json(session_groups_payload(&state, &session.id).await?))
}

/// 把 `StoreError::Invalid` 映射为字段校验错误（其余按通用错误处理）。
fn store_validation(error: wc_store::StoreError) -> HttpError {
    match error {
        wc_store::StoreError::Invalid(message) => {
            HttpError(ApiError::new(ErrorCode::Validation, message))
        }
        other => HttpError::from(other),
    }
}
