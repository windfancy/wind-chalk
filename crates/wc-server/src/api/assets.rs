//! 资产管理接口（0.3.5）：全局资产库的显性 CRUD 与事实管理（与会话剥离）。
//!
//! - `GET  /api/assets`：全局资产列表（`?kind=&q=` 过滤），每条带所属资产组与资产事实；
//! - `POST /api/assets`：登记全局资产（无会话归属）；
//! - `PATCH /api/assets/{id}`：改展示名 / 属性（kind 与 value 不可变）；
//! - `DELETE /api/assets/{id}`：删除资产并级联清理事实、组成员、会话发现授权、锚点/边与引用；
//! - `POST /api/assets/{id}/facts` / `DELETE /api/assets/{id}/facts/{fact_id}`：资产事实增删。
//!
//! 资产组与会话绑定见 `api/asset_groups.rs`。

use super::*;

/// 资产列表查询参数。
#[derive(Debug, Default, Deserialize)]
pub struct AssetsQuery {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub q: Option<String>,
}

/// `GET /api/assets`：全局资产库列表。
pub async fn list_assets(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AssetsQuery>,
) -> Result<Json<Value>, HttpError> {
    let kind_filter = query
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty() && *text != "all");
    let needle = query
        .q
        .as_deref()
        .map(|text| text.trim().to_ascii_lowercase())
        .filter(|text| !text.is_empty());
    let rows = state
        .store
        .list_assets_filtered(kind_filter, needle.as_deref(), 1000)
        .await
        .map_err(HttpError::from)?;
    let groups = state
        .store
        .list_asset_groups()
        .await
        .map_err(HttpError::from)?;
    let filtered: Vec<_> = rows
        .into_iter()
        .filter(|row| {
            let Some(needle) = &needle else {
                return true;
            };
            row.kind != "ip"
                || row.value.to_ascii_lowercase().contains(needle)
                || row.label.to_ascii_lowercase().contains(needle)
                || wc_core::net::ip_matches_query(&row.value, needle)
        })
        .collect();
    let asset_ids: Vec<String> = filtered.iter().map(|row| row.id.clone()).collect();
    let all_facts = state
        .store
        .list_asset_facts_for_assets(&asset_ids)
        .await
        .map_err(HttpError::from)?;
    let mut facts_by_asset: std::collections::HashMap<String, Vec<wc_store::AssetFactRow>> =
        std::collections::HashMap::new();
    for fact in all_facts {
        facts_by_asset
            .entry(fact.asset_id.clone())
            .or_default()
            .push(fact);
    }
    let mut items = Vec::new();
    for row in filtered {
        let facts = facts_by_asset.remove(&row.id).unwrap_or_default();
        let asset_groups: Vec<Value> = groups
            .iter()
            .filter(|group| group.asset_ids.iter().any(|id| id == &row.id))
            .map(|group| json!({ "id": group.id, "name": group.name }))
            .collect();
        items.push(json!({
            "id": row.id,
            "kind": row.kind,
            "value": row.value,
            "label": row.label,
            "attributes_json": row.attributes_json,
            "source_tool": row.source_tool,
            "evidence_id": row.evidence_id,
            "created_session_id": row.created_session_id,
            "first_seen_at": row.first_seen_at,
            "last_seen_at": row.last_seen_at,
            "groups": asset_groups,
            "facts_count": facts.len(),
            "asset_facts": facts.iter().map(|fact| json!({
                "id": fact.id,
                "fact_type": fact.fact_type,
                "value": fact.value,
                "evidence_id": fact.evidence_id,
                "source_tool": fact.source_tool,
                "created_at": fact.created_at,
            })).collect::<Vec<_>>(),
        }));
    }
    Ok(Json(json!({
        "count": items.len(),
        "assets": items,
        "groups": groups.iter().map(|group| json!({
            "id": group.id,
            "name": group.name,
            "description": group.description,
            "created_at": group.created_at,
            "updated_at": group.updated_at,
            "asset_ids": group.asset_ids,
            "asset_count": group.asset_ids.len(),
        })).collect::<Vec<_>>(),
    })))
}

/// `POST /api/assets`：登记全局资产（无会话归属；加入资产组并经会话绑定后授权）。
#[derive(Debug, Deserialize)]
pub struct CreateAssetBody {
    pub kind: String,
    pub value: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub attributes_json: Option<String>,
    #[serde(default)]
    pub evidence_id: Option<String>,
}

pub async fn create_asset(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateAssetBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let kind = body.kind.trim();
    if !wc_store::ASSET_KINDS.contains(&kind) {
        return Err(validation(vec![FieldProblem::new(
            "kind",
            format!("资产类型只能是 {}", wc_store::ASSET_KINDS.join(" / ")),
        )]));
    }
    let value = body.value.trim();
    if value.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "value",
            "资产值不能为空",
        )]));
    }
    if value.chars().count() > 500 {
        return Err(validation(vec![FieldProblem::new(
            "value",
            "资产值过长（上限 500 字符）",
        )]));
    }
    let asset = state
        .store
        .upsert_asset(wc_store::NewAsset {
            created_session_id: None,
            kind: kind.to_string(),
            value: value.to_string(),
            label: body
                .label
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty()),
            attributes_json: body.attributes_json,
            source_tool: Some("user".to_string()),
            evidence_id: body.evidence_id,
        })
        .await
        .map_err(HttpError::from)?;
    Ok((StatusCode::CREATED, Json(json!({ "asset": asset }))))
}

/// `PATCH /api/assets/{id}`：改展示名 / 属性。
#[derive(Debug, Deserialize)]
pub struct UpdateAssetBody {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub attributes_json: Option<String>,
}

pub async fn update_asset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<UpdateAssetBody>,
) -> Result<Json<Value>, HttpError> {
    let existing = state
        .store
        .get_asset(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("资产不存在: {id}"),
            ))
        })?;
    let label = body.label.map(|text| text.trim().to_string());
    if label.is_none() && body.attributes_json.is_none() {
        return Err(validation(vec![FieldProblem::new(
            "label",
            "至少提供 label 或 attributes_json 之一",
        )]));
    }
    let updated = state
        .store
        .update_asset(&existing.id, label, body.attributes_json)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("资产不存在: {id}"),
            ))
        })?;
    Ok(Json(json!({ "asset": updated })))
}

/// `DELETE /api/assets/{id}`：删除全局资产并级联清理。
pub async fn delete_asset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let deleted = state
        .store
        .delete_asset(&id)
        .await
        .map_err(HttpError::from)?;
    if !deleted {
        return Err(HttpError(ApiError::new(
            ErrorCode::NotFound,
            format!("资产不存在: {id}"),
        )));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// `POST /api/assets/{id}/facts`：给资产追加一条事实。
#[derive(Debug, Deserialize)]
pub struct CreateAssetFactBody {
    pub fact_type: String,
    pub value: String,
    #[serde(default)]
    pub evidence_id: Option<String>,
}

pub async fn add_asset_fact(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<CreateAssetFactBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let asset = state
        .store
        .get_asset(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("资产不存在: {id}"),
            ))
        })?;
    let fact_type = body.fact_type.trim();
    let value = body.value.trim();
    if fact_type.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "fact_type",
            "事实类型不能为空（如 fingerprint / port / tech）",
        )]));
    }
    if value.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "value",
            "事实内容不能为空",
        )]));
    }
    let fact = state
        .store
        .add_asset_fact(wc_store::NewAssetFact {
            session_id: asset
                .created_session_id
                .clone()
                .unwrap_or_else(|| "user".to_string()),
            asset_id: asset.id,
            fact_type: fact_type.to_string(),
            value: value.to_string(),
            evidence_id: body
                .evidence_id
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty()),
            source_tool: Some("user".to_string()),
        })
        .await
        .map_err(HttpError::from)?;
    Ok((StatusCode::CREATED, Json(json!({ "fact": fact }))))
}

/// `DELETE /api/assets/{id}/facts/{fact_id}`：删除一条资产事实。
pub async fn delete_asset_fact(
    State(state): State<Arc<AppState>>,
    Path((id, fact_id)): Path<(String, String)>,
) -> Result<Json<Value>, HttpError> {
    let asset = state
        .store
        .get_asset(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("资产不存在: {id}"),
            ))
        })?;
    let deleted = state
        .store
        .delete_asset_fact(&asset.id, &fact_id)
        .await
        .map_err(HttpError::from)?;
    if !deleted {
        return Err(HttpError(ApiError::new(
            ErrorCode::NotFound,
            format!("资产事实不存在: {fact_id}"),
        )));
    }
    Ok(Json(json!({ "deleted": true })))
}
