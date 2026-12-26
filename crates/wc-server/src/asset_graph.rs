//! 全局资产库关系图数据（`GET /api/asset-graph?group_ids=...`）：
//! 聚合 `assets` + `asset_facts` + 跨会话探索锚点/事实/血缘，按授权资产组过滤。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::HttpError;
use crate::state::AppState;

#[derive(Debug, Default, Deserialize)]
pub struct AssetGraphQuery {
    /// 逗号分隔的资产组 id（空 = 全库资产）。
    #[serde(default)]
    pub group_ids: Option<String>,
}

/// `GET /api/asset-graph`：按资产组过滤的全局资产—事实—证据/节点关系图数据。
pub async fn asset_graph(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AssetGraphQuery>,
) -> Result<Json<Value>, HttpError> {
    let groups = state
        .store
        .list_asset_groups()
        .await
        .map_err(HttpError::from)?;
    let selected_groups: BTreeSet<String> = query
        .group_ids
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let all_assets = state
        .store
        .list_assets(None, 10_000)
        .await
        .map_err(HttpError::from)?;
    let allowed_asset_ids: Option<BTreeSet<String>> = if selected_groups.is_empty() {
        None
    } else {
        Some(
            groups
                .iter()
                .filter(|group| selected_groups.contains(&group.id))
                .flat_map(|group| group.asset_ids.iter().cloned())
                .collect(),
        )
    };
    let assets: Vec<_> = all_assets
        .into_iter()
        .filter(|asset| {
            allowed_asset_ids
                .as_ref()
                .is_none_or(|allowed| allowed.contains(&asset.id))
        })
        .collect();
    let asset_ids: Vec<String> = assets.iter().map(|asset| asset.id.clone()).collect();
    let asset_id_set: BTreeSet<String> = asset_ids.iter().cloned().collect();

    let asset_facts = state
        .store
        .list_asset_facts_for_assets(&asset_ids)
        .await
        .map_err(HttpError::from)?;
    let all_anchors = state
        .store
        .list_all_exploration_anchors()
        .await
        .map_err(HttpError::from)?;
    let mut session_ids = BTreeSet::new();
    let anchors: Vec<_> = all_anchors
        .into_iter()
        .filter(|anchor| asset_id_set.contains(&anchor.asset_id))
        .collect();
    for anchor in &anchors {
        session_ids.insert(anchor.session_id.clone());
    }
    let mut facts = Vec::new();
    let mut edges = Vec::new();
    for session_id in &session_ids {
        let rows = state
            .store
            .list_exploration_facts(session_id, 200)
            .await
            .map_err(HttpError::from)?;
        for row in rows {
            let linked = row
                .asset_ids
                .iter()
                .any(|id| asset_id_set.contains(id))
                || anchors.iter().any(|anchor| {
                    anchor.session_id == *session_id && anchor.node_id == row.id
                });
            if linked {
                facts.push(row);
            }
        }
        let session_edges = state
            .store
            .list_exploration_edges(session_id, 500)
            .await
            .map_err(HttpError::from)?;
        for edge in session_edges {
            edges.push(json!({
                "session_id": edge.session_id,
                "src_type": edge.src_type,
                "src_id": edge.src_id,
                "rel": edge.rel,
                "dst_type": edge.dst_type,
                "dst_id": edge.dst_id,
            }));
        }
    }
    let mut sessions = BTreeMap::new();
    for session_id in &session_ids {
        if let Some(row) = state
            .store
            .get_session(session_id)
            .await
            .map_err(HttpError::from)?
        {
            sessions.insert(
                session_id.clone(),
                json!({ "id": row.id, "title": row.title, "status": row.status }),
            );
        }
    }

    Ok(Json(json!({
        "selected_groups": selected_groups,
        "groups": groups,
        "assets": assets,
        "asset_facts": asset_facts,
        "anchors": anchors,
        "facts": facts,
        "edges": edges,
        "sessions": sessions,
    })))
}
