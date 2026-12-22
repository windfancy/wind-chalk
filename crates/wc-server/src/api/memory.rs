//! 由 `api.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// `GET /api/memory?scope=&status=&session_id=&day=&kind=&q=&limit=`：列出/搜索记忆。
pub async fn list_memory(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    // 0.2.0：候选 TTL 过期归档（0 = 关闭）；保留数据，只把 status 改为 rejected 并标记原因。
    let ttl_days = settings_map(&state)
        .await
        .map(|settings| {
            wc_core::settings::int_or(
                settings.get("memory.candidate_ttl_days"),
                "memory.candidate_ttl_days",
            )
        })
        .unwrap_or(30);
    let _ = crate::memory::expire_candidates(&state.store, ttl_days).await;
    let filter = wc_store::MemoryFilter {
        scope: query.get("scope").cloned(),
        status: query.get("status").cloned(),
        session_id: query.get("session_id").cloned(),
        day: query.get("day").cloned(),
        kind: query.get("kind").cloned(),
        query: query.get("q").cloned(),
        limit: query
            .get("limit")
            .and_then(|value| value.parse().ok())
            .unwrap_or(200),
    };
    let entries = crate::memory::list(&state.store, filter).await?;
    Ok(Json(json!({ "entries": entries })))
}

/// `POST /api/memory`：人工写一条记忆（直接 accepted；跨库重复会被拒）。
pub async fn remember_memory(
    State(state): State<Arc<AppState>>,
    Json(body): Json<crate::memory::RememberInput>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let entry = crate::memory::remember(&state.store, body).await?;
    Ok((StatusCode::CREATED, Json(json!({ "entry": entry }))))
}

/// `POST /api/memory/relate`：写一条实体关系（subject --predicate--> object）。
pub async fn relate_memory(
    State(state): State<Arc<AppState>>,
    Json(body): Json<crate::memory::RelateInput>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let entry = crate::memory::relate(&state.store, body).await?;
    Ok((StatusCode::CREATED, Json(json!({ "entry": entry }))))
}

/// `GET /api/memory/graph`：实体关系图（节点 + 边）。
pub async fn memory_graph(State(state): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    Ok(Json(crate::memory::graph(&state.store).await?))
}

/// `PATCH /api/memory/{id}`：编辑（长期条目会转回候选）。
pub async fn edit_memory(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<crate::memory::EditInput>,
) -> Result<Json<Value>, HttpError> {
    let entry = crate::memory::edit(&state.store, &id, body).await?;
    Ok(Json(json!({ "entry": entry })))
}

/// `DELETE /api/memory/{id}`。
pub async fn delete_memory(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let deleted = state
        .store
        .delete_memory(&id)
        .await
        .map_err(|error| HttpError(error.to_api()))?;
    if !deleted {
        return Err(HttpError::new(
            ErrorCode::NotFound,
            format!("记忆不存在: {id}"),
        ));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// `POST /api/memory/{id}/accept`：接受候选进长期库。
pub async fn accept_memory(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let entry = crate::memory::accept(&state.store, &id).await?;
    Ok(Json(json!({ "entry": entry })))
}

/// `POST /api/memory/{id}/reject`：拒绝候选。
pub async fn reject_memory(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let entry = crate::memory::reject(&state.store, &id).await?;
    Ok(Json(json!({ "entry": entry })))
}

/// `POST /api/memory/{id}/move` 的请求体。
#[derive(Debug, Deserialize)]
pub struct MoveMemoryBody {
    pub scope: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub day: Option<String>,
}

/// `POST /api/memory/{id}/move`：换库（撞上目标库同一条会被拒）。
pub async fn move_memory(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<MoveMemoryBody>,
) -> Result<Json<Value>, HttpError> {
    let Some(scope) = wc_agent::MemoryScope::parse(&body.scope) else {
        return Err(validation(vec![FieldProblem::new(
            "scope",
            "scope 只能是 session / daily / long_term",
        )]));
    };
    let entry = crate::memory::move_entry(
        &state.store,
        &id,
        scope,
        body.session_id.as_deref(),
        body.day.as_deref(),
    )
    .await?;
    Ok(Json(json!({ "entry": entry })))
}

// ---------------------------------------------------------------- 0.2.0：批量候选与召回记录

/// `POST /api/memory/bulk` 的请求体：`{ ids, action: "accept" | "reject" | "delete" }`。
#[derive(Debug, Deserialize)]
pub struct BulkMemoryBody {
    pub ids: Vec<String>,
    pub action: String,
}

/// `POST /api/memory/bulk`：批量接受/拒绝/删除候选（逐条结果，不整体失败）。
pub async fn bulk_memory(
    State(state): State<Arc<AppState>>,
    Json(body): Json<BulkMemoryBody>,
) -> Result<Json<Value>, HttpError> {
    let result = crate::memory::bulk(&state.store, body.ids, &body.action).await?;
    Ok(Json(result))
}

/// `GET /api/memory/recalls?session_id=&limit=`：最近记忆召回记录（新的在前）。
pub async fn list_memory_recalls(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let session_id = query.get("session_id").cloned();
    let limit = query
        .get("limit")
        .and_then(|value| value.parse().ok())
        .unwrap_or(50);
    let rows = state
        .store
        .list_memory_recalls(session_id.as_deref(), limit)
        .await
        .map_err(|error| HttpError(error.to_api()))?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let injected_ids: Vec<String> =
                serde_json::from_str(&row.injected_ids_json).unwrap_or_default();
            json!({
                "id": row.id,
                "session_id": row.session_id,
                "run_id": row.run_id,
                "query": row.query,
                "injected_ids": injected_ids,
                "candidates_count": row.candidates_count,
                "injected_count": row.injected_count,
                "block_tokens": row.block_tokens,
                "created_at": row.created_at,
            })
        })
        .collect();
    Ok(Json(json!({ "recalls": items })))
}

// ---------------------------------------------------------------- 提示资源（§5.4）
