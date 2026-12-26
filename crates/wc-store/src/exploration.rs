//! 探索图仓储（迁移 0014）：事实 / 血缘边 / 资产锚点。
//!
//! - `exploration_facts`：节点/工具产出的结构化情报（`fact` 已确认、`negative` 已否定、`finding` 发现）；
//! - `exploration_edges`：血缘边（`node --yields--> fact`、`node --proves--> finding` 等）；
//! - `exploration_anchors`：把节点 / 事实 / 发现锚定到资产（覆盖度按锚点判定）。
//!
//! 所有行归属 `session_id`；边与锚点按唯一键去重（`INSERT OR IGNORE`）。

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::store_channel::SqliteStore;
use crate::{Result, StoreError};

/// 事实种类：`fact` 已确认情报 / `negative` 已否定方向 / `finding` 漏洞发现。
pub const FACT_KINDS: &[&str] = &["fact", "negative", "finding"];

/// 血缘边关系：产出 / 证明 / 覆盖 / 派生。
pub const EDGE_RELS: &[&str] = &["yields", "proves", "covers", "derived_from"];

/// 锚点主体类型：计划节点 / 事实 / 发现。
pub const ANCHOR_NODE_TYPES: &[&str] = &["node", "fact", "finding"];

#[derive(Debug, Clone)]
pub struct NewExplorationFact {
    pub session_id: String,
    pub run_id: Option<String>,
    pub node_key: Option<String>,
    /// `fact` / `negative` / `finding`。
    pub kind: String,
    pub fact_type: String,
    pub content: String,
    pub asset_ids: Vec<String>,
    pub evidence_ids: Vec<String>,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplorationFactRow {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub node_key: Option<String>,
    pub kind: String,
    pub fact_type: String,
    pub content: String,
    pub asset_ids: Vec<String>,
    pub evidence_ids: Vec<String>,
    pub source: String,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub struct NewExplorationEdge {
    pub session_id: String,
    pub src_type: String,
    pub src_id: String,
    pub rel: String,
    pub dst_type: String,
    pub dst_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplorationEdgeRow {
    pub id: i64,
    pub session_id: String,
    pub src_type: String,
    pub src_id: String,
    pub rel: String,
    pub dst_type: String,
    pub dst_id: String,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub struct NewExplorationAnchor {
    pub session_id: String,
    pub node_type: String,
    pub node_id: String,
    pub asset_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplorationAnchorRow {
    pub id: i64,
    pub session_id: String,
    pub node_type: String,
    pub node_id: String,
    pub asset_id: String,
    pub created_at: String,
}

fn parse_string_list(text: Option<String>) -> Vec<String> {
    text.and_then(|value| serde_json::from_str::<Vec<String>>(&value).ok())
        .unwrap_or_default()
}

impl SqliteStore {
    /// 写入一条探索事实（内容去首尾空白；空内容拒绝）。
    pub async fn add_exploration_fact(
        &self,
        input: NewExplorationFact,
    ) -> Result<ExplorationFactRow> {
        if !FACT_KINDS.contains(&input.kind.as_str()) {
            return Err(StoreError::Invalid(format!(
                "未知事实种类: {}（允许 {}）",
                input.kind,
                FACT_KINDS.join("/")
            )));
        }
        let content = input.content.trim().to_string();
        if content.is_empty() {
            return Err(StoreError::Invalid(
                "exploration_fact 的 content 不能为空".into(),
            ));
        }
        let id = wc_core::ids::new_id("efact");
        let now = wc_core::clock::now_rfc3339();
        let asset_ids_json =
            serde_json::to_string(&input.asset_ids).unwrap_or_else(|_| "[]".into());
        let evidence_ids_json =
            serde_json::to_string(&input.evidence_ids).unwrap_or_else(|_| "[]".into());
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO exploration_facts(id, session_id, run_id, node_key, kind, fact_type,
                                                   content, asset_ids_json, evidence_ids_json, source, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        id,
                        input.session_id,
                        input.run_id,
                        input.node_key,
                        input.kind,
                        input.fact_type,
                        content,
                        asset_ids_json,
                        evidence_ids_json,
                        input.source,
                        now,
                    ],
                )?;
                conn.query_row(
                    "SELECT id, session_id, run_id, node_key, kind, fact_type, content,
                            asset_ids_json, evidence_ids_json, source, created_at
                     FROM exploration_facts WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok(ExplorationFactRow {
                            id: row.get(0)?,
                            session_id: row.get(1)?,
                            run_id: row.get(2)?,
                            node_key: row.get(3)?,
                            kind: row.get(4)?,
                            fact_type: row.get(5)?,
                            content: row.get(6)?,
                            asset_ids: parse_string_list(row.get(7)?),
                            evidence_ids: parse_string_list(row.get(8)?),
                            source: row.get(9)?,
                            created_at: row.get(10)?,
                        })
                    },
                )
                .map_err(Into::into)
            })
            .await
    }

    /// 按会话查询探索事实（最新在前；`limit <= 0` 取默认 200，上限 1000）。
    pub async fn list_exploration_facts(
        &self,
        session_id: &str,
        limit: i64,
    ) -> Result<Vec<ExplorationFactRow>> {
        let session_id = session_id.to_string();
        let limit = if limit <= 0 { 200 } else { limit.min(1000) };
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, run_id, node_key, kind, fact_type, content,
                            asset_ids_json, evidence_ids_json, source, created_at
                     FROM exploration_facts WHERE session_id = ?1
                     ORDER BY created_at DESC, id DESC LIMIT ?2",
                )?;
                let rows = stmt
                    .query_map(params![session_id, limit], |row| {
                        Ok(ExplorationFactRow {
                            id: row.get(0)?,
                            session_id: row.get(1)?,
                            run_id: row.get(2)?,
                            node_key: row.get(3)?,
                            kind: row.get(4)?,
                            fact_type: row.get(5)?,
                            content: row.get(6)?,
                            asset_ids: parse_string_list(row.get(7)?),
                            evidence_ids: parse_string_list(row.get(8)?),
                            source: row.get(9)?,
                            created_at: row.get(10)?,
                        })
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// 追加一条血缘边（重复自动忽略）。
    pub async fn add_exploration_edge(&self, input: NewExplorationEdge) -> Result<()> {
        if !EDGE_RELS.contains(&input.rel.as_str()) {
            return Err(StoreError::Invalid(format!("未知血缘关系: {}", input.rel)));
        }
        if input.src_id.trim().is_empty() || input.dst_id.trim().is_empty() {
            return Err(StoreError::Invalid("血缘边 src_id/dst_id 不能为空".into()));
        }
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT OR IGNORE INTO exploration_edges(session_id, src_type, src_id, rel,
                                                             dst_type, dst_id, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        input.session_id,
                        input.src_type,
                        input.src_id,
                        input.rel,
                        input.dst_type,
                        input.dst_id,
                        now,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// 按会话查询血缘边（最新在前；上限 1000）。
    pub async fn list_exploration_edges(
        &self,
        session_id: &str,
        limit: i64,
    ) -> Result<Vec<ExplorationEdgeRow>> {
        let session_id = session_id.to_string();
        let limit = if limit <= 0 { 500 } else { limit.min(2000) };
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, src_type, src_id, rel, dst_type, dst_id, created_at
                     FROM exploration_edges WHERE session_id = ?1
                     ORDER BY id ASC LIMIT ?2",
                )?;
                let rows = stmt
                    .query_map(params![session_id, limit], |row| {
                        Ok(ExplorationEdgeRow {
                            id: row.get(0)?,
                            session_id: row.get(1)?,
                            src_type: row.get(2)?,
                            src_id: row.get(3)?,
                            rel: row.get(4)?,
                            dst_type: row.get(5)?,
                            dst_id: row.get(6)?,
                            created_at: row.get(7)?,
                        })
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// 追加一条资产锚点（重复自动忽略）。
    pub async fn add_exploration_anchor(&self, input: NewExplorationAnchor) -> Result<()> {
        if !ANCHOR_NODE_TYPES.contains(&input.node_type.as_str()) {
            return Err(StoreError::Invalid(format!(
                "未知锚点主体类型: {}",
                input.node_type
            )));
        }
        if input.node_id.trim().is_empty() || input.asset_id.trim().is_empty() {
            return Err(StoreError::Invalid("锚点 node_id/asset_id 不能为空".into()));
        }
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT OR IGNORE INTO exploration_anchors(session_id, node_type, node_id,
                                                               asset_id, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        input.session_id,
                        input.node_type,
                        input.node_id,
                        input.asset_id,
                        now,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// 全库资产锚点（全局资产关系图用）。
    pub async fn list_all_exploration_anchors(
        &self,
    ) -> Result<Vec<ExplorationAnchorRow>> {
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, node_type, node_id, asset_id, created_at
                     FROM exploration_anchors ORDER BY id ASC",
                )?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok(ExplorationAnchorRow {
                            id: row.get(0)?,
                            session_id: row.get(1)?,
                            node_type: row.get(2)?,
                            node_id: row.get(3)?,
                            asset_id: row.get(4)?,
                            created_at: row.get(5)?,
                        })
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// 按会话查询全部资产锚点。
    pub async fn list_exploration_anchors(
        &self,
        session_id: &str,
    ) -> Result<Vec<ExplorationAnchorRow>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, node_type, node_id, asset_id, created_at
                     FROM exploration_anchors WHERE session_id = ?1 ORDER BY id ASC",
                )?;
                let rows = stmt
                    .query_map(params![session_id], |row| {
                        Ok(ExplorationAnchorRow {
                            id: row.get(0)?,
                            session_id: row.get(1)?,
                            node_type: row.get(2)?,
                            node_id: row.get(3)?,
                            asset_id: row.get(4)?,
                            created_at: row.get(5)?,
                        })
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::migrations;

    fn store() -> SqliteStore {
        let db = Db::open_in_memory().unwrap();
        db.run_sync(|conn| {
            migrations::apply(conn)?;
            Ok(())
        })
        .unwrap();
        SqliteStore::new(db)
    }

    fn fact(kind: &str, content: &str) -> NewExplorationFact {
        NewExplorationFact {
            session_id: "s1".into(),
            run_id: Some("r1".into()),
            node_key: Some("T1".into()),
            kind: kind.into(),
            fact_type: "result".into(),
            content: content.into(),
            asset_ids: vec!["asset_1".into()],
            evidence_ids: vec!["ev_1".into()],
            source: "verifier".into(),
        }
    }

    #[tokio::test]
    async fn facts_store_and_validate() {
        let store = store();
        let saved = store
            .add_exploration_fact(fact("fact", "  /api/order 存在越权  "))
            .await
            .unwrap();
        assert_eq!(saved.content, "/api/order 存在越权");
        assert_eq!(saved.kind, "fact");
        assert_eq!(saved.asset_ids, vec!["asset_1".to_string()]);
        assert_eq!(saved.evidence_ids, vec!["ev_1".to_string()]);
        assert!(saved.id.starts_with("efact_"));

        store
            .add_exploration_fact(fact("negative", "SSRF 已否定：内网地址被过滤"))
            .await
            .unwrap();
        let rows = store.list_exploration_facts("s1", 0).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|row| row.kind == "negative"));

        assert!(
            store
                .add_exploration_fact(fact("bogus", "x"))
                .await
                .is_err()
        );
        assert!(
            store
                .add_exploration_fact(fact("fact", "   "))
                .await
                .is_err()
        );
        assert!(
            store
                .list_exploration_facts("other", 0)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn edges_and_anchors_dedupe() {
        let store = store();
        let edge = NewExplorationEdge {
            session_id: "s1".into(),
            src_type: "node".into(),
            src_id: "T1".into(),
            rel: "yields".into(),
            dst_type: "fact".into(),
            dst_id: "efact_1".into(),
        };
        store.add_exploration_edge(edge.clone()).await.unwrap();
        store.add_exploration_edge(edge).await.unwrap();
        let edges = store.list_exploration_edges("s1", 0).await.unwrap();
        assert_eq!(edges.len(), 1, "重复边应去重");
        assert_eq!(edges[0].rel, "yields");
        assert!(
            store
                .add_exploration_edge(NewExplorationEdge {
                    session_id: "s1".into(),
                    src_type: "node".into(),
                    src_id: "T1".into(),
                    rel: "bogus".into(),
                    dst_type: "fact".into(),
                    dst_id: "efact_1".into(),
                })
                .await
                .is_err()
        );

        let anchor = NewExplorationAnchor {
            session_id: "s1".into(),
            node_type: "node".into(),
            node_id: "T1".into(),
            asset_id: "asset_1".into(),
        };
        store.add_exploration_anchor(anchor.clone()).await.unwrap();
        store.add_exploration_anchor(anchor).await.unwrap();
        let anchors = store.list_exploration_anchors("s1").await.unwrap();
        assert_eq!(anchors.len(), 1, "重复锚点应去重");
        assert!(
            store
                .add_exploration_anchor(NewExplorationAnchor {
                    session_id: "s1".into(),
                    node_type: "bogus".into(),
                    node_id: "T1".into(),
                    asset_id: "asset_1".into(),
                })
                .await
                .is_err()
        );
    }
}
