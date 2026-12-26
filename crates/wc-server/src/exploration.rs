//! 探索图视图（事实 / 血缘 / 锚点 / 资产覆盖度）：工具、规划上下文与 HTTP 接口共用同一份计算。

use std::collections::BTreeSet;

use serde_json::{Value, json};

use wc_store::{
    AssetRow, ExplorationAnchorRow, ExplorationFactRow, NewExplorationAnchor, NewExplorationEdge,
    SqliteStore, TrafficRecordRow,
};

/// 截断文本到指定字符数。
pub fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        text.chars().take(limit).collect::<String>() + "…"
    }
}

/// 校验资产 id 都属于该会话的授权资产（绑定资产组 ∪ 本会话发现），返回非法 id 列表。
pub async fn unknown_asset_ids(
    store: &SqliteStore,
    session_id: &str,
    asset_ids: &[String],
) -> Result<Vec<String>, String> {
    if asset_ids.is_empty() {
        return Ok(Vec::new());
    }
    let assets = store
        .list_session_assets(session_id, None, 10_000)
        .await
        .map_err(|error| error.to_string())?;
    let known: BTreeSet<&str> = assets.iter().map(|asset| asset.id.as_str()).collect();
    Ok(asset_ids
        .iter()
        .filter(|id| !known.contains(id.as_str()))
        .cloned()
        .collect())
}

/// 记录一条事实的输入（打包参数，避免超长参数列表）。
pub struct FactInput<'a> {
    pub session_id: &'a str,
    pub run_id: Option<&'a str>,
    pub node_key: Option<&'a str>,
    pub kind: &'a str,
    pub fact_type: &'a str,
    pub content: &'a str,
    pub asset_ids: &'a [String],
    pub evidence_ids: &'a [String],
    pub source: &'a str,
}

/// 记录一条事实并补全血缘与锚点：
/// - `node_key` 存在时写 `node --yields--> fact`，并把节点本身也锚定到这些资产；
/// - 每条 `asset_id` 写 `fact --covers--> asset`（锚点表）。
pub async fn record_fact_with_links(
    store: &SqliteStore,
    input: FactInput<'_>,
) -> Result<ExplorationFactRow, String> {
    let FactInput {
        session_id,
        run_id,
        node_key,
        kind,
        fact_type,
        content,
        asset_ids,
        evidence_ids,
        source,
    } = input;
    let fact = store
        .add_exploration_fact(wc_store::NewExplorationFact {
            session_id: session_id.to_string(),
            run_id: run_id.map(str::to_string),
            node_key: node_key.map(str::to_string),
            kind: kind.to_string(),
            fact_type: fact_type.to_string(),
            content: content.to_string(),
            asset_ids: asset_ids.to_vec(),
            evidence_ids: evidence_ids.to_vec(),
            source: source.to_string(),
        })
        .await
        .map_err(|error| error.to_string())?;
    if let Some(node_key) = node_key.filter(|key| !key.trim().is_empty()) {
        store
            .add_exploration_edge(NewExplorationEdge {
                session_id: session_id.to_string(),
                src_type: "node".into(),
                src_id: node_key.to_string(),
                rel: "yields".into(),
                dst_type: "fact".into(),
                dst_id: fact.id.clone(),
            })
            .await
            .map_err(|error| error.to_string())?;
    }
    for asset_id in asset_ids {
        store
            .add_exploration_anchor(NewExplorationAnchor {
                session_id: session_id.to_string(),
                node_type: "fact".into(),
                node_id: fact.id.clone(),
                asset_id: asset_id.clone(),
            })
            .await
            .map_err(|error| error.to_string())?;
        store
            .add_exploration_edge(NewExplorationEdge {
                session_id: session_id.to_string(),
                src_type: "fact".into(),
                src_id: fact.id.clone(),
                rel: "covers".into(),
                dst_type: "asset".into(),
                dst_id: asset_id.clone(),
            })
            .await
            .map_err(|error| error.to_string())?;
        if let Some(node_key) = node_key.filter(|key| !key.trim().is_empty()) {
            store
                .add_exploration_anchor(NewExplorationAnchor {
                    session_id: session_id.to_string(),
                    node_type: "node".into(),
                    node_id: node_key.to_string(),
                    asset_id: asset_id.clone(),
                })
                .await
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(fact)
}

/// 把一条发现写入探索图（`kind=finding` 事实 + finding 锚点 + `covers`/`proves` 边）。
///
/// `finding_record` 工具与人工在数据共享看板新增的情报共用这一入口，保证两处口径一致。
pub struct FindingLinkInput<'a> {
    pub session_id: &'a str,
    pub finding_id: &'a str,
    pub fact_type: &'a str,
    pub content: &'a str,
    pub node_key: Option<&'a str>,
    pub asset_ids: &'a [String],
    pub evidence_ids: &'a [String],
    pub source: &'a str,
}

pub async fn link_finding(
    store: &SqliteStore,
    input: FindingLinkInput<'_>,
) -> Result<ExplorationFactRow, String> {
    let FindingLinkInput {
        session_id,
        finding_id,
        fact_type,
        content,
        node_key,
        asset_ids,
        evidence_ids,
        source,
    } = input;
    let fact = record_fact_with_links(
        store,
        FactInput {
            session_id,
            run_id: None,
            node_key,
            kind: "finding",
            fact_type,
            content,
            asset_ids,
            evidence_ids,
            source,
        },
    )
    .await?;
    for asset_id in asset_ids {
        store
            .add_exploration_anchor(NewExplorationAnchor {
                session_id: session_id.to_string(),
                node_type: "finding".into(),
                node_id: finding_id.to_string(),
                asset_id: asset_id.clone(),
            })
            .await
            .map_err(|error| error.to_string())?;
        store
            .add_exploration_edge(NewExplorationEdge {
                session_id: session_id.to_string(),
                src_type: "finding".into(),
                src_id: finding_id.to_string(),
                rel: "covers".into(),
                dst_type: "asset".into(),
                dst_id: asset_id.clone(),
            })
            .await
            .map_err(|error| error.to_string())?;
    }
    if let Some(node_key) = node_key.filter(|key| !key.trim().is_empty()) {
        store
            .add_exploration_edge(NewExplorationEdge {
                session_id: session_id.to_string(),
                src_type: "node".into(),
                src_id: node_key.to_string(),
                rel: "proves".into(),
                dst_type: "finding".into(),
                dst_id: finding_id.to_string(),
            })
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(fact)
}

/// 计算单个资产的覆盖条目（锚点优先；没有锚点时回退到资产事实/流量/证据）。
fn coverage_item(
    asset: &AssetRow,
    asset_facts_count: usize,
    facts: &[ExplorationFactRow],
    anchors: &[ExplorationAnchorRow],
    traffic: &[TrafficRecordRow],
) -> Value {
    let asset_anchors: Vec<&ExplorationAnchorRow> = anchors
        .iter()
        .filter(|anchor| anchor.asset_id == asset.id)
        .collect();
    let tested_by: Vec<String> = asset_anchors
        .iter()
        .filter(|anchor| anchor.node_type == "node")
        .map(|anchor| anchor.node_id.clone())
        .collect();
    let anchored_fact_ids: BTreeSet<&str> = asset_anchors
        .iter()
        .filter(|anchor| anchor.node_type == "fact")
        .map(|anchor| anchor.node_id.as_str())
        .collect();
    let anchored_finding_ids: BTreeSet<&str> = asset_anchors
        .iter()
        .filter(|anchor| anchor.node_type == "finding")
        .map(|anchor| anchor.node_id.as_str())
        .collect();
    let related: Vec<&ExplorationFactRow> = facts
        .iter()
        .filter(|fact| {
            fact.asset_ids.iter().any(|id| id == &asset.id)
                || anchored_fact_ids.contains(fact.id.as_str())
        })
        .collect();
    let negative_count = related
        .iter()
        .filter(|fact| fact.kind == "negative")
        .count();
    // `finding_record` 会同时写一条 finding 事实与一条 finding 锚点（同一发现），取两者较大值避免重复计数。
    let findings_count = related
        .iter()
        .filter(|fact| fact.kind == "finding")
        .count()
        .max(anchored_finding_ids.len());
    let has_traffic = traffic.iter().any(|row| {
        row.endpoint.contains(&asset.value) || asset.value.contains(row.endpoint.as_str())
    });
    let anchored = !asset_anchors.is_empty();
    let covered = anchored
        || !related.is_empty()
        || asset_facts_count > 0
        || has_traffic
        || asset.evidence_id.is_some();
    json!({
        "id": asset.id,
        "kind": asset.kind,
        "value": asset.value,
        "label": asset.label,
        "covered": covered,
        "anchored": anchored,
        "tested_by": tested_by,
        "asset_facts_count": asset_facts_count,
        "fact_ids": related.iter().map(|fact| fact.id.clone()).collect::<Vec<_>>(),
        "finding_ids": anchored_finding_ids.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
        "facts_count": related.len(),
        "negative_count": negative_count,
        "findings_count": findings_count,
        "traffic": has_traffic,
        "evidence": asset.evidence_id.is_some(),
        "facts": related
            .iter()
            .take(8)
            .map(|fact| json!({
                "id": fact.id,
                "kind": fact.kind,
                "content": clip(&fact.content, 200),
                "node_key": fact.node_key,
            }))
            .collect::<Vec<_>>(),
    })
}

/// 组装整个探索视图（事实 + 血缘 + 锚点 + 覆盖度 + 子代理摘要）。
pub async fn build_exploration(store: &SqliteStore, session_id: &str) -> Result<Value, String> {
    let assets = store
        .list_session_assets(session_id, None, 10_000)
        .await
        .map_err(|error| error.to_string())?;
    let facts = store
        .list_exploration_facts(session_id, 500)
        .await
        .map_err(|error| error.to_string())?;
    let edges = store
        .list_exploration_edges(session_id, 1000)
        .await
        .map_err(|error| error.to_string())?;
    let anchors = store
        .list_exploration_anchors(session_id)
        .await
        .map_err(|error| error.to_string())?;
    let traffic = store
        .list_traffic_records(session_id, 1000)
        .await
        .map_err(|error| error.to_string())?;
    let findings = store
        .list_board_findings(session_id)
        .await
        .map_err(|error| error.to_string())?;
    let subagents = store
        .list_subagents(session_id)
        .await
        .map_err(|error| error.to_string())?;

    let mut items: Vec<Value> = Vec::with_capacity(assets.len());
    for asset in &assets {
        let asset_facts = store
            .list_asset_facts(&asset.id)
            .await
            .map_err(|error| error.to_string())?;
        items.push(coverage_item(
            asset,
            asset_facts.len(),
            &facts,
            &anchors,
            &traffic,
        ));
    }
    let covered_count = items
        .iter()
        .filter(|item| item["covered"].as_bool().unwrap_or(false))
        .count();
    let uncovered: Vec<Value> = items
        .iter()
        .filter(|item| !item["covered"].as_bool().unwrap_or(false))
        .map(|item| {
            json!({
                "id": item["id"],
                "kind": item["kind"],
                "value": item["value"],
            })
        })
        .collect();
    let total = items.len();

    Ok(json!({
        "facts": facts.iter().map(|fact| json!({
            "id": fact.id,
            "node_key": fact.node_key,
            "kind": fact.kind,
            "fact_type": fact.fact_type,
            "content": fact.content,
            "asset_ids": fact.asset_ids,
            "evidence_ids": fact.evidence_ids,
            "source": fact.source,
            "created_at": fact.created_at,
        })).collect::<Vec<_>>(),
        "edges": edges.iter().map(|edge| json!({
            "src_type": edge.src_type,
            "src_id": edge.src_id,
            "rel": edge.rel,
            "dst_type": edge.dst_type,
            "dst_id": edge.dst_id,
            "created_at": edge.created_at,
        })).collect::<Vec<_>>(),
        "anchors": anchors.iter().map(|anchor| json!({
            "node_type": anchor.node_type,
            "node_id": anchor.node_id,
            "asset_id": anchor.asset_id,
            "created_at": anchor.created_at,
        })).collect::<Vec<_>>(),
        "findings": findings.iter().map(|finding| json!({
            "id": finding.id,
            "kind": finding.kind,
            "content": finding.content,
            "task_id": finding.task_id,
            "source": finding.source,
            "created_at": finding.created_at,
        })).collect::<Vec<_>>(),
        "subagents": subagents.iter().take(20).map(|row| json!({
            "id": row.id,
            "name": row.name,
            "status": row.status,
            "result_summary": row.result_summary.as_deref().map(|text| clip(text, 300)),
            "error": row.error,
            "created_at": row.created_at,
        })).collect::<Vec<_>>(),
        "coverage": {
            "assets_total": total,
            "covered": covered_count,
            "uncovered": uncovered.len(),
            "coverage_percent": if total == 0 { 0.0 } else { (covered_count as f64 / total as f64) * 100.0 },
            "assets": items,
            "uncovered_assets": uncovered,
        },
    }))
}
