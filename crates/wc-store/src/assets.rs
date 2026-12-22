//! 安全测试资产底座（迁移 0011）：资产、资产事实、流量记录索引。
//!
//! 所有行都归属 `session_id`，通过 `evidence_id` 关联内容寻址证据库；
//! 同一会话内 `(kind, value)` 唯一，重复登记只刷新 `last_seen_at` 与合并字段。

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::store_channel::SqliteStore;
use crate::{Result, StoreError};

/// 资产类型（与后续 `asset_upsert` / `asset_query` 工具共用）。
pub const ASSET_KINDS: &[&str] = &["domain", "subdomain", "ip", "service", "endpoint", "app"];

#[derive(Debug, Clone)]
pub struct NewAsset {
    pub session_id: String,
    pub kind: String,
    pub value: String,
    pub label: Option<String>,
    pub attributes_json: Option<String>,
    pub source_tool: Option<String>,
    pub evidence_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetRow {
    pub id: String,
    pub session_id: String,
    pub kind: String,
    pub value: String,
    pub label: String,
    pub attributes_json: Option<String>,
    pub source_tool: Option<String>,
    pub evidence_id: Option<String>,
    pub first_seen_at: String,
    pub last_seen_at: String,
}

#[derive(Debug, Clone)]
pub struct NewAssetFact {
    pub session_id: String,
    pub asset_id: String,
    pub fact_type: String,
    pub value: String,
    pub evidence_id: Option<String>,
    pub source_tool: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetFactRow {
    pub id: String,
    pub session_id: String,
    pub asset_id: String,
    pub fact_type: String,
    pub value: String,
    pub evidence_id: Option<String>,
    pub source_tool: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub struct NewTrafficRecord {
    pub session_id: String,
    pub run_id: Option<String>,
    pub tool_call_id: Option<String>,
    /// `request` / `response`。
    pub direction: String,
    pub endpoint: String,
    pub status_code: Option<i64>,
    pub evidence_id: String,
    pub meta_json: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrafficRecordRow {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub tool_call_id: Option<String>,
    pub direction: String,
    pub endpoint: String,
    pub status_code: Option<i64>,
    pub evidence_id: String,
    pub meta_json: Option<String>,
    pub created_at: String,
}

impl SqliteStore {
    /// 登记或刷新一条资产；同一会话内 `(kind, value)` 复用原行。
    pub async fn upsert_asset(&self, input: NewAsset) -> Result<AssetRow> {
        if !ASSET_KINDS.contains(&input.kind.as_str()) {
            return Err(StoreError::Invalid(format!("未知资产类型: {}", input.kind)));
        }
        let value = input.value.trim().to_ascii_lowercase();
        if value.is_empty() {
            return Err(StoreError::Invalid("资产 value 不能为空".into()));
        }
        let id = wc_core::ids::new_id("asset");
        let now = wc_core::clock::now_rfc3339();
        let key_kind = input.kind.clone();
        let key_value = value.clone();
        let label = input.label.unwrap_or_default();
        let attrs = input.attributes_json.clone();
        let source_tool = input.source_tool.clone();
        let evidence_id = input.evidence_id.clone();

        self.db()
            .run(move |conn| {
                let existing: Option<String> = conn
                    .query_row(
                        "SELECT id FROM assets WHERE session_id = ?1 AND kind = ?2 AND value = ?3",
                        params![input.session_id, key_kind, key_value],
                        |row| row.get(0),
                    )
                    .optional()?;
                let row_id = match existing {
                    Some(existing) => {
                        conn.execute(
                            "UPDATE assets SET last_seen_at = ?1,
                                               label = CASE WHEN ?2 != '' THEN ?2 ELSE label END,
                                               attributes_json = COALESCE(?3, attributes_json),
                                               source_tool = COALESCE(?4, source_tool),
                                               evidence_id = COALESCE(?5, evidence_id)
                                         WHERE id = ?6",
                            params![now, label, attrs, source_tool, evidence_id, existing],
                        )?;
                        existing
                    }
                    None => {
                        conn.execute(
                            "INSERT INTO assets(id, session_id, kind, value, label, attributes_json,
                                                source_tool, evidence_id, first_seen_at, last_seen_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
                            params![
                                id,
                                input.session_id,
                                input.kind,
                                value,
                                label,
                                attrs,
                                source_tool,
                                evidence_id,
                                now
                            ],
                        )?;
                        id
                    }
                };
                conn.query_row(
                    "SELECT id, session_id, kind, value, label, attributes_json, source_tool,
                            evidence_id, first_seen_at, last_seen_at
                     FROM assets WHERE id = ?1",
                    params![row_id],
                    |row| {
                        Ok(AssetRow {
                            id: row.get(0)?,
                            session_id: row.get(1)?,
                            kind: row.get(2)?,
                            value: row.get(3)?,
                            label: row.get(4)?,
                            attributes_json: row.get(5)?,
                            source_tool: row.get(6)?,
                            evidence_id: row.get(7)?,
                            first_seen_at: row.get(8)?,
                            last_seen_at: row.get(9)?,
                        })
                    },
                )
                .map_err(Into::into)
            })
            .await
    }

    /// 按会话查询资产；`kind` 为 `Some` 时过滤类型，`limit <= 0` 时取默认上限 200。
    pub async fn list_assets(
        &self,
        session_id: &str,
        kind: Option<&str>,
        limit: i64,
    ) -> Result<Vec<AssetRow>> {
        let session_id = session_id.to_string();
        let kind = kind.map(str::to_string);
        let limit = if limit <= 0 { 200 } else { limit.min(1000) };
        self.db()
            .run(move |conn| {
                let sql = "SELECT id, session_id, kind, value, label, attributes_json, source_tool,
                                  evidence_id, first_seen_at, last_seen_at
                           FROM assets WHERE session_id = ?1 AND (?2 IS NULL OR kind = ?2)
                           ORDER BY last_seen_at DESC, value ASC LIMIT ?3";
                let mut stmt = conn.prepare(sql)?;
                let rows = stmt
                    .query_map(params![session_id, kind, limit], |row| {
                        Ok(AssetRow {
                            id: row.get(0)?,
                            session_id: row.get(1)?,
                            kind: row.get(2)?,
                            value: row.get(3)?,
                            label: row.get(4)?,
                            attributes_json: row.get(5)?,
                            source_tool: row.get(6)?,
                            evidence_id: row.get(7)?,
                            first_seen_at: row.get(8)?,
                            last_seen_at: row.get(9)?,
                        })
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// 给资产追加一条事实（指纹 / 端口 / 技术栈 / 漏洞线索）。
    pub async fn add_asset_fact(&self, input: NewAssetFact) -> Result<AssetFactRow> {
        if input.fact_type.trim().is_empty() || input.value.trim().is_empty() {
            return Err(StoreError::Invalid("asset_fact 的 fact_type/value 不能为空".into()));
        }
        let id = wc_core::ids::new_id("afact");
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let exists: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM assets WHERE id = ?1 AND session_id = ?2",
                    params![input.asset_id, input.session_id],
                    |row| row.get(0),
                )?;
                if exists == 0 {
                    return Err(StoreError::Invalid("资产不存在或不属于该会话".into()));
                }
                conn.execute(
                    "INSERT INTO asset_facts(id, session_id, asset_id, fact_type, value,
                                             evidence_id, source_tool, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        id,
                        input.session_id,
                        input.asset_id,
                        input.fact_type,
                        input.value,
                        input.evidence_id,
                        input.source_tool,
                        now
                    ],
                )?;
                conn.query_row(
                    "SELECT id, session_id, asset_id, fact_type, value, evidence_id, source_tool, created_at
                     FROM asset_facts WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok(AssetFactRow {
                            id: row.get(0)?,
                            session_id: row.get(1)?,
                            asset_id: row.get(2)?,
                            fact_type: row.get(3)?,
                            value: row.get(4)?,
                            evidence_id: row.get(5)?,
                            source_tool: row.get(6)?,
                            created_at: row.get(7)?,
                        })
                    },
                )
                .map_err(Into::into)
            })
            .await
    }

    /// 查询资产下的全部事实。
    pub async fn list_asset_facts(&self, asset_id: &str) -> Result<Vec<AssetFactRow>> {
        let asset_id = asset_id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, asset_id, fact_type, value, evidence_id, source_tool, created_at
                     FROM asset_facts WHERE asset_id = ?1 ORDER BY created_at DESC",
                )?;
                let rows = stmt
                    .query_map(params![asset_id], |row| {
                        Ok(AssetFactRow {
                            id: row.get(0)?,
                            session_id: row.get(1)?,
                            asset_id: row.get(2)?,
                            fact_type: row.get(3)?,
                            value: row.get(4)?,
                            evidence_id: row.get(5)?,
                            source_tool: row.get(6)?,
                            created_at: row.get(7)?,
                        })
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// 记录一条请求/响应流量索引（原文在 `evidence_id` 指向的内容寻址文件）。
    pub async fn add_traffic_record(&self, input: NewTrafficRecord) -> Result<TrafficRecordRow> {
        if !matches!(input.direction.as_str(), "request" | "response") {
            return Err(StoreError::Invalid(format!(
                "未知流量方向: {}",
                input.direction
            )));
        }
        if input.endpoint.trim().is_empty() || input.evidence_id.trim().is_empty() {
            return Err(StoreError::Invalid("traffic_records 的 endpoint/evidence_id 不能为空".into()));
        }
        let id = wc_core::ids::new_id("traffic");
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO traffic_records(id, session_id, run_id, tool_call_id, direction,
                                                 endpoint, status_code, evidence_id, meta_json, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        id,
                        input.session_id,
                        input.run_id,
                        input.tool_call_id,
                        input.direction,
                        input.endpoint,
                        input.status_code,
                        input.evidence_id,
                        input.meta_json,
                        now
                    ],
                )?;
                conn.query_row(
                    "SELECT id, session_id, run_id, tool_call_id, direction, endpoint, status_code,
                            evidence_id, meta_json, created_at
                     FROM traffic_records WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok(TrafficRecordRow {
                            id: row.get(0)?,
                            session_id: row.get(1)?,
                            run_id: row.get(2)?,
                            tool_call_id: row.get(3)?,
                            direction: row.get(4)?,
                            endpoint: row.get(5)?,
                            status_code: row.get(6)?,
                            evidence_id: row.get(7)?,
                            meta_json: row.get(8)?,
                            created_at: row.get(9)?,
                        })
                    },
                )
                .map_err(Into::into)
            })
            .await
    }

    /// 按会话查询流量记录（`limit <= 0` 取默认上限 200）。
    pub async fn list_traffic_records(
        &self,
        session_id: &str,
        limit: i64,
    ) -> Result<Vec<TrafficRecordRow>> {
        let session_id = session_id.to_string();
        let limit = if limit <= 0 { 200 } else { limit.min(1000) };
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, run_id, tool_call_id, direction, endpoint, status_code,
                            evidence_id, meta_json, created_at
                     FROM traffic_records WHERE session_id = ?1
                     ORDER BY created_at DESC LIMIT ?2",
                )?;
                let rows = stmt
                    .query_map(params![session_id, limit], |row| {
                        Ok(TrafficRecordRow {
                            id: row.get(0)?,
                            session_id: row.get(1)?,
                            run_id: row.get(2)?,
                            tool_call_id: row.get(3)?,
                            direction: row.get(4)?,
                            endpoint: row.get(5)?,
                            status_code: row.get(6)?,
                            evidence_id: row.get(7)?,
                            meta_json: row.get(8)?,
                            created_at: row.get(9)?,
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

    #[tokio::test]
    async fn upsert_dedupes_and_fact_links_to_asset() {
        let store = store();
        let first = store
            .upsert_asset(NewAsset {
                session_id: "s1".into(),
                kind: "domain".into(),
                value: "Example.COM".into(),
                label: None,
                attributes_json: None,
                source_tool: Some("dns_resolve".into()),
                evidence_id: Some("ev_1".into()),
            })
            .await
            .unwrap();
        assert_eq!(first.value, "example.com");
        let second = store
            .upsert_asset(NewAsset {
                session_id: "s1".into(),
                kind: "domain".into(),
                value: "example.com".into(),
                label: Some("主域".into()),
                attributes_json: Some(r#"{"asn":123}"#.into()),
                source_tool: None,
                evidence_id: None,
            })
            .await
            .unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(second.label, "主域");
        assert_eq!(second.evidence_id.as_deref(), Some("ev_1"));

        let list = store.list_assets("s1", Some("domain"), 0).await.unwrap();
        assert_eq!(list.len(), 1);
        assert!(
            store
                .upsert_asset(NewAsset {
                    session_id: "s1".into(),
                    kind: "bogus".into(),
                    value: "x".into(),
                    label: None,
                    attributes_json: None,
                    source_tool: None,
                    evidence_id: None,
                })
                .await
                .is_err()
        );

        let fact = store
            .add_asset_fact(NewAssetFact {
                session_id: "s1".into(),
                asset_id: first.id.clone(),
                fact_type: "fingerprint".into(),
                value: "nginx/1.24".into(),
                evidence_id: Some("ev_2".into()),
                source_tool: Some("web_fingerprint".into()),
            })
            .await
            .unwrap();
        assert_eq!(fact.asset_id, first.id);
        let facts = store.list_asset_facts(&first.id).await.unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].value, "nginx/1.24");
        assert!(
            store
                .add_asset_fact(NewAssetFact {
                    session_id: "other".into(),
                    asset_id: first.id.clone(),
                    fact_type: "note".into(),
                    value: "x".into(),
                    evidence_id: None,
                    source_tool: None,
                })
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn traffic_records_store_and_query() {
        let store = store();
        let row = store
            .add_traffic_record(NewTrafficRecord {
                session_id: "s1".into(),
                run_id: Some("r_1".into()),
                tool_call_id: Some("tc_1".into()),
                direction: "response".into(),
                endpoint: "https://example.com/api".into(),
                status_code: Some(200),
                evidence_id: "ev_9".into(),
                meta_json: Some(r#"{"method":"GET"}"#.into()),
            })
            .await
            .unwrap();
        assert_eq!(row.status_code, Some(200));
        let rows = store.list_traffic_records("s1", 0).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].evidence_id, "ev_9");
        assert!(
            store
                .add_traffic_record(NewTrafficRecord {
                    session_id: "s1".into(),
                    run_id: None,
                    tool_call_id: None,
                    direction: "invalid".into(),
                    endpoint: "https://example.com".into(),
                    status_code: None,
                    evidence_id: "ev_10".into(),
                    meta_json: None,
                })
                .await
                .is_err()
        );
    }
}
