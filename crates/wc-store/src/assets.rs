//! 安全测试资产底座（迁移 0011 / 0016）：全局资产库、资产组、会话授权与流量记录索引。
//!
//! - **资产库是全局的**（`assets` 按 `(kind, value)` 全库唯一，`created_session_id` 只记来源）；
//!   不再隶属某个会话。
//! - **资产事实** `asset_facts` 挂在资产上（`session_id` 记来源会话）。
//! - **资产组** `asset_groups` + `asset_group_members`（资产可属于多个组）；会话通过
//!   `session_asset_groups` 绑定组，获得这些组内资产的授权。
//! - 会话内 `asset_upsert` 新登记/更新的资产记入 `session_discovered_assets`，自动授权给
//!   当前会话（不依赖组绑定），组绑定仍决定其它会话可见性。

use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::store_channel::SqliteStore;
use crate::{Result, StoreError};

/// 资产类型（与后续 `asset_upsert` / `asset_query` 工具共用）。
pub const ASSET_KINDS: &[&str] = &["domain", "subdomain", "ip", "service", "endpoint", "app"];

/// 资产列（顺序与 [`AssetRow`] 一致）。
const ASSET_COLUMNS: &str = "id, kind, value, label, attributes_json, source_tool, evidence_id, \
     created_session_id, first_seen_at, last_seen_at";

#[derive(Debug, Clone)]
pub struct NewAsset {
    /// 登记/发现来源会话：写入 `created_session_id` 并自动授权给该会话；
    /// 资产库页面直接登记时为 `None`。
    pub created_session_id: Option<String>,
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
    pub kind: String,
    pub value: String,
    pub label: String,
    pub attributes_json: Option<String>,
    pub source_tool: Option<String>,
    pub evidence_id: Option<String>,
    /// 首次登记来源会话（可空：资产库页面手工登记）。
    pub created_session_id: Option<String>,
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

/// 新建/修改资产组的输入。
#[derive(Debug, Clone)]
pub struct NewAssetGroup {
    pub name: String,
    pub description: String,
}

/// 资产组（`asset_ids` 为当前成员资产 id，按加入顺序）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetGroupRow {
    pub id: String,
    pub name: String,
    pub description: String,
    pub created_at: String,
    pub updated_at: String,
    pub asset_ids: Vec<String>,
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

fn row_to_asset(row: &rusqlite::Row<'_>) -> rusqlite::Result<AssetRow> {
    Ok(AssetRow {
        id: row.get(0)?,
        kind: row.get(1)?,
        value: row.get(2)?,
        label: row.get(3)?,
        attributes_json: row.get(4)?,
        source_tool: row.get(5)?,
        evidence_id: row.get(6)?,
        created_session_id: row.get(7)?,
        first_seen_at: row.get(8)?,
        last_seen_at: row.get(9)?,
    })
}

fn row_to_group(row: &rusqlite::Row<'_>) -> rusqlite::Result<AssetGroupRow> {
    Ok(AssetGroupRow {
        id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
        asset_ids: Vec::new(),
    })
}

fn group_members(conn: &rusqlite::Connection, group_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT asset_id FROM asset_group_members WHERE group_id = ?1
         ORDER BY added_at ASC, asset_id ASC",
    )?;
    let rows = stmt.query_map(params![group_id], |row| row.get::<_, String>(0))?;
    rows.collect()
}

fn validate_group_name(text: &str) -> Result<String> {
    let name = text.trim();
    if name.is_empty() {
        return Err(StoreError::Invalid("资产组名称不能为空".into()));
    }
    if name.chars().count() > 80 {
        return Err(StoreError::Invalid("资产组名称过长（上限 80 字符）".into()));
    }
    Ok(name.to_string())
}

fn dedupe_ids(ids: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for id in ids {
        let id = id.trim();
        if !id.is_empty() && seen.insert(id.to_string()) {
            out.push(id.to_string());
        }
    }
    out
}

/// 在已有 `ip` 网段资产中找覆盖给定单 IP 的最具体（前缀最长，其次最近使用）网段资产 id。
/// endpoint（URL）规范化：只把 scheme 与 host 部分转小写，path/query 原样保留。
fn normalize_endpoint_value(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(pos) = trimmed.find("://") else {
        return trimmed.to_string();
    };
    let (scheme, rest) = trimmed.split_at(pos);
    let rest = &rest[3..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    format!(
        "{}://{}{}",
        scheme.to_ascii_lowercase(),
        rest[..end].to_ascii_lowercase(),
        &rest[end..]
    )
}

impl SqliteStore {
    // ------------------------------------------------------------ 全局资产库

    /// 登记或刷新一条资产；全库按 `(kind, value)` 去重。`created_session_id` 有值时
    /// 同时把资产自动授权给该会话（`session_discovered_assets`）。
    pub async fn upsert_asset(&self, input: NewAsset) -> Result<AssetRow> {
        if !ASSET_KINDS.contains(&input.kind.as_str()) {
            return Err(StoreError::Invalid(format!("未知资产类型: {}", input.kind)));
        }
        let kind = input.kind.clone();
        let is_ip = kind == "ip";
        // ip 资产支持网段（CIDR）：单 IP 或 CIDR，统一规范化（/32 → 单地址，网段 → 网络地址/前缀）。
        let value = if is_ip {
            wc_core::net::normalize_ip_asset(&input.value).map_err(StoreError::Invalid)?
        } else if kind == "endpoint" {
            // endpoint（URL）只把 scheme/host 转小写，path 与 query 保持原始大小写。
            let value = normalize_endpoint_value(&input.value);
            if value.is_empty() {
                return Err(StoreError::Invalid("资产 value 不能为空".into()));
            }
            value
        } else {
            let value = input.value.trim().to_ascii_lowercase();
            if value.is_empty() {
                return Err(StoreError::Invalid("资产 value 不能为空".into()));
            }
            value
        };
        let id = wc_core::ids::new_id("asset");
        let now = wc_core::clock::now_rfc3339();
        let label = input.label.unwrap_or_default();
        let attrs = input.attributes_json;
        let source_tool = input.source_tool;
        let evidence_id = input.evidence_id;
        let session_id = input.created_session_id;
        self.db()
            .run(move |conn| {
                let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let exact: Option<String> = tx
                    .query_row(
                        "SELECT id FROM assets WHERE kind = ?1 AND value = ?2",
                        params![kind, value],
                        |row| row.get(0),
                    )
                    .optional()?;
                // 单 IP 与网段是各自独立的资产行（不再把单 IP 合并到已有 CIDR 资产里，
                // 避免返回值变成网段地址导致调用方对象错位）。
                let existing = exact;
                let row_id = match existing {
                    Some(existing) => {
                        tx.execute(
                            "UPDATE assets SET last_seen_at = ?1,
                                   label = CASE WHEN ?2 != '' THEN ?2 ELSE label END,
                                   attributes_json = COALESCE(?3, attributes_json),
                                   source_tool = COALESCE(?4, source_tool),
                                   evidence_id = COALESCE(?5, evidence_id),
                                   created_session_id = COALESCE(created_session_id, ?6)
                             WHERE id = ?7",
                            params![now, label, attrs, source_tool, evidence_id, session_id, existing],
                        )?;
                        existing
                    }
                    None => {
                        tx.execute(
                            "INSERT INTO assets(id, kind, value, label, attributes_json,
                                                source_tool, evidence_id, created_session_id,
                                                first_seen_at, last_seen_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
                            params![
                                id,
                                kind,
                                value,
                                label,
                                attrs,
                                source_tool,
                                evidence_id,
                                session_id,
                                now
                            ],
                        )?;
                        id
                    }
                };
                if let Some(session_id) = &session_id {
                    tx.execute(
                        "INSERT OR IGNORE INTO session_discovered_assets(session_id, asset_id, discovered_at)
                         VALUES (?1, ?2, ?3)",
                        params![session_id, row_id, now],
                    )?;
                }
                let row = tx.query_row(
                    &format!("SELECT {ASSET_COLUMNS} FROM assets WHERE id = ?1"),
                    params![row_id],
                    row_to_asset,
                )?;
                tx.commit()?;
                Ok(row)
            })
            .await
    }

    /// 资产库全量查询（`kind` 为 `Some` 时按类型过滤；`limit <= 0` 取默认 200，上限 10000）。
    pub async fn list_assets(&self, kind: Option<&str>, limit: i64) -> Result<Vec<AssetRow>> {
        let kind = kind.map(str::to_string);
        let limit = if limit <= 0 { 200 } else { limit.min(10_000) };
        self.db()
            .run(move |conn| {
                let sql = format!(
                    "SELECT {ASSET_COLUMNS} FROM assets
                     WHERE (?1 IS NULL OR kind = ?1)
                     ORDER BY last_seen_at DESC, value ASC LIMIT ?2"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params![kind, limit], row_to_asset)?;
                let rows = rows.collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// 资产库筛选列表（kind 与关键词下推 SQL；IP/CIDR 覆盖匹配由调用方补一层内存过滤）。
    pub async fn list_assets_filtered(
        &self,
        kind: Option<&str>,
        needle: Option<&str>,
        limit: i64,
    ) -> Result<Vec<AssetRow>> {
        let kind = kind.map(str::to_string);
        let needle = needle.map(|text| text.to_ascii_lowercase());
        let limit = if limit <= 0 { 200 } else { limit.min(10_000) };
        self.db()
            .run(move |conn| {
                let sql = format!(
                    "SELECT {ASSET_COLUMNS} FROM assets
                     WHERE (?1 IS NULL OR kind = ?1)
                       AND (
                           ?2 IS NULL
                           OR lower(value) LIKE ?3 ESCAPE '\\'
                           OR lower(IFNULL(label, '')) LIKE ?3 ESCAPE '\\'
                           OR kind = 'ip'
                       )
                     ORDER BY last_seen_at DESC, value ASC LIMIT ?4"
                );
                let pattern = needle.as_ref().map(|q| {
                    format!(
                        "%{}%",
                        q.replace('\\', "\\\\")
                            .replace('%', "\\%")
                            .replace('_', "\\_")
                    )
                });
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params![kind, needle, pattern, limit], row_to_asset)?;
                let rows = rows.collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// 批量读取多条资产的事实（避免逐资产 N+1 查询）。
    pub async fn list_asset_facts_for_assets(
        &self,
        asset_ids: &[String],
    ) -> Result<Vec<AssetFactRow>> {
        if asset_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = asset_ids.to_vec();
        self.db()
            .run(move |conn| {
                let placeholders = std::iter::repeat_n("?", ids.len())
                    .collect::<Vec<_>>()
                    .join(",");
                let sql = format!(
                    "SELECT id, session_id, asset_id, fact_type, value, evidence_id, source_tool, created_at
                     FROM asset_facts WHERE asset_id IN ({placeholders})
                     ORDER BY created_at ASC, rowid ASC"
                );
                let mut stmt = conn.prepare(&sql)?;
                let params_iter = rusqlite::params_from_iter(ids.iter());
                let rows = stmt
                    .query_map(params_iter, |row| {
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

    /// 会话被授权的资产：绑定资产组的并集 ∪ 本会话新发现/登记的资产。
    pub async fn list_session_assets(
        &self,
        session_id: &str,
        kind: Option<&str>,
        limit: i64,
    ) -> Result<Vec<AssetRow>> {
        let session_id = session_id.to_string();
        let kind = kind.map(str::to_string);
        let limit = if limit <= 0 { 200 } else { limit.min(10_000) };
        self.db()
            .run(move |conn| {
                let sql = format!(
                    "SELECT {ASSET_COLUMNS} FROM assets
                     WHERE (?2 IS NULL OR kind = ?2)
                       AND id IN (
                           SELECT gm.asset_id FROM asset_group_members gm
                             JOIN session_asset_groups sg ON sg.group_id = gm.group_id
                            WHERE sg.session_id = ?1
                           UNION
                           SELECT sd.asset_id FROM session_discovered_assets sd
                            WHERE sd.session_id = ?1
                       )
                     ORDER BY last_seen_at DESC, value ASC LIMIT ?3"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params![session_id, kind, limit], row_to_asset)?;
                let rows = rows.collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// 按 id 取单条资产（不存在返回 `None`）。
    pub async fn get_asset(&self, id: &str) -> Result<Option<AssetRow>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                conn.query_row(
                    &format!("SELECT {ASSET_COLUMNS} FROM assets WHERE id = ?1"),
                    params![id],
                    row_to_asset,
                )
                .optional()
                .map_err(Into::into)
            })
            .await
    }

    /// 更新资产的展示名 / 属性（`kind` 与 `value` 不可变，避免破坏锚点与去重键）。
    pub async fn update_asset(
        &self,
        id: &str,
        label: Option<String>,
        attributes_json: Option<String>,
    ) -> Result<Option<AssetRow>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE assets SET
                        label = COALESCE(?2, label),
                        attributes_json = COALESCE(?3, attributes_json),
                        last_seen_at = ?4
                     WHERE id = ?1",
                    params![id, label, attributes_json, wc_core::clock::now_rfc3339()],
                )?;
                if changed == 0 {
                    return Ok(None);
                }
                conn.query_row(
                    &format!("SELECT {ASSET_COLUMNS} FROM assets WHERE id = ?1"),
                    params![id],
                    row_to_asset,
                )
                .optional()
                .map_err(Into::into)
            })
            .await
    }

    /// 删除全局资产：清理资产事实、组成员、会话发现授权、全部会话的锚点/边，
    /// 以及探索事实与计划节点里的 `asset_ids` 引用。
    pub async fn delete_asset(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                let exists: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM assets WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )?;
                if exists == 0 {
                    return Ok(false);
                }
                transaction.execute("DELETE FROM asset_facts WHERE asset_id = ?1", params![id])?;
                transaction.execute(
                    "DELETE FROM asset_group_members WHERE asset_id = ?1",
                    params![id],
                )?;
                transaction.execute(
                    "DELETE FROM session_discovered_assets WHERE asset_id = ?1",
                    params![id],
                )?;
                transaction.execute(
                    "DELETE FROM exploration_anchors WHERE asset_id = ?1",
                    params![id],
                )?;
                transaction.execute(
                    "DELETE FROM exploration_edges
                      WHERE (src_type = 'asset' AND src_id = ?1)
                         OR (dst_type = 'asset' AND dst_id = ?1)",
                    params![id],
                )?;
                // JSON 数组列：exploration_facts（id TEXT）与 plan_nodes（id INTEGER），统一按文本 id 匹配。
                for table in ["exploration_facts", "plan_nodes"] {
                    let rows: Vec<(String, String)> = {
                        let mut stmt = transaction.prepare(&format!(
                            "SELECT CAST(id AS TEXT), asset_ids_json FROM {table}
                             WHERE asset_ids_json LIKE ?1"
                        ))?;
                        let mapped = stmt.query_map(params![format!("%{id}%")], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })?;
                        mapped.collect::<rusqlite::Result<Vec<_>>>()?
                    };
                    for (row_id, text) in rows {
                        let mut ids: Vec<String> = serde_json::from_str(&text).unwrap_or_default();
                        let before = ids.len();
                        ids.retain(|item| item != &id);
                        if ids.len() != before {
                            transaction.execute(
                                &format!("UPDATE {table} SET asset_ids_json = ?2 WHERE id = ?1"),
                                params![
                                    row_id,
                                    serde_json::to_string(&ids).unwrap_or_else(|_| "[]".into())
                                ],
                            )?;
                        }
                    }
                }
                transaction.execute("DELETE FROM assets WHERE id = ?1", params![id])?;
                transaction.commit()?;
                Ok(true)
            })
            .await
    }

    // ------------------------------------------------------------ 资产事实（全局挂资产）

    /// 给资产追加一条事实（指纹 / 端口 / 技术栈 / 漏洞线索）。`session_id` 只记来源。
    pub async fn add_asset_fact(&self, input: NewAssetFact) -> Result<AssetFactRow> {
        if input.fact_type.trim().is_empty() || input.value.trim().is_empty() {
            return Err(StoreError::Invalid(
                "asset_fact 的 fact_type/value 不能为空".into(),
            ));
        }
        let id = wc_core::ids::new_id("afact");
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let exists: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM assets WHERE id = ?1",
                    params![input.asset_id],
                    |row| row.get(0),
                )?;
                if exists == 0 {
                    return Err(StoreError::Invalid("资产不存在".into()));
                }
                // 相同 (asset_id, fact_type, value) 去重：已存在则更新证据/来源并返回原行。
                let existing_id: Option<String> = conn
                    .query_row(
                        "SELECT id FROM asset_facts WHERE asset_id = ?1 AND fact_type = ?2 AND value = ?3 LIMIT 1",
                        params![input.asset_id, input.fact_type, input.value],
                        |row| row.get(0),
                    )
                    .optional()?;
                let row_id = match existing_id {
                    Some(existing) => {
                        conn.execute(
                            "UPDATE asset_facts SET evidence_id = COALESCE(?2, evidence_id),
                                    source_tool = COALESCE(?3, source_tool), created_at = ?4
                             WHERE id = ?1",
                            params![existing, input.evidence_id, input.source_tool, now],
                        )?;
                        existing
                    }
                    None => {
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
                        id
                    }
                };
                conn.query_row(
                    "SELECT id, session_id, asset_id, fact_type, value, evidence_id, source_tool, created_at
                     FROM asset_facts WHERE id = ?1",
                    params![row_id],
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

    /// 删除一条资产事实（校验属于该资产）；返回是否删除。
    pub async fn delete_asset_fact(&self, asset_id: &str, fact_id: &str) -> Result<bool> {
        let asset_id = asset_id.to_string();
        let fact_id = fact_id.to_string();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "DELETE FROM asset_facts WHERE id = ?1 AND asset_id = ?2",
                    params![fact_id, asset_id],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    // ------------------------------------------------------------ 资产组

    /// 列出全部资产组（含成员资产 id）。
    pub async fn list_asset_groups(&self) -> Result<Vec<AssetGroupRow>> {
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT g.id, g.name, g.description, g.created_at, g.updated_at,
                            COALESCE((SELECT json_group_array(gm.asset_id) FROM asset_group_members gm
                                       WHERE gm.group_id = g.id), '[]')
                     FROM asset_groups g ORDER BY g.created_at ASC, g.name ASC",
                )?;
                let rows = stmt.query_map([], |row| {
                    let mut group = row_to_group(row)?;
                    let members_json: String = row.get(5)?;
                    group.asset_ids =
                        serde_json::from_str::<Vec<String>>(&members_json).unwrap_or_default();
                    Ok(group)
                })?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await
    }

    /// 按 id 取资产组（含成员）。
    pub async fn get_asset_group(&self, id: &str) -> Result<Option<AssetGroupRow>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let mut group = conn
                    .query_row(
                        "SELECT id, name, description, created_at, updated_at
                         FROM asset_groups WHERE id = ?1",
                        params![id],
                        row_to_group,
                    )
                    .optional()?;
                if let Some(group) = group.as_mut() {
                    group.asset_ids = group_members(conn, &group.id)?;
                }
                Ok(group)
            })
            .await
    }

    /// 新建资产组（名称唯一）。
    pub async fn create_asset_group(&self, input: NewAssetGroup) -> Result<AssetGroupRow> {
        let name = validate_group_name(&input.name)?;
        let description = input.description.trim().to_string();
        let id = wc_core::ids::new_id("agroup");
        let now = wc_core::clock::now_rfc3339();
        let now_clone = now.clone();
        self.db()
            .run(move |conn| {
                let duplicate: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM asset_groups WHERE name = ?1",
                    params![name],
                    |row| row.get(0),
                )?;
                if duplicate > 0 {
                    return Err(StoreError::Invalid(format!("资产组名称已存在: {name}")));
                }
                conn.execute(
                    "INSERT INTO asset_groups(id, name, description, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?4)",
                    params![id, name, description, now],
                )?;
                Ok(AssetGroupRow {
                    id,
                    name,
                    description,
                    created_at: now_clone.clone(),
                    updated_at: now_clone,
                    asset_ids: Vec::new(),
                })
            })
            .await
    }

    /// 改资产组名称/说明（`None` 表示不改；名称不能为空且不能重名）。
    pub async fn update_asset_group(
        &self,
        id: &str,
        name: Option<String>,
        description: Option<String>,
    ) -> Result<Option<AssetGroupRow>> {
        let id = id.to_string();
        let name = match name {
            Some(text) => Some(validate_group_name(&text)?),
            None => None,
        };
        let description = description.map(|text| text.trim().to_string());
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let exists: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM asset_groups WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )?;
                if exists == 0 {
                    return Ok(None);
                }
                if let Some(name) = &name {
                    let duplicate: i64 = conn.query_row(
                        "SELECT COUNT(*) FROM asset_groups WHERE name = ?1 AND id != ?2",
                        params![name, id],
                        |row| row.get(0),
                    )?;
                    if duplicate > 0 {
                        return Err(StoreError::Invalid(format!("资产组名称已存在: {name}")));
                    }
                }
                conn.execute(
                    "UPDATE asset_groups SET
                        name = COALESCE(?2, name),
                        description = COALESCE(?3, description),
                        updated_at = ?4
                     WHERE id = ?1",
                    params![id, name, description, now],
                )?;
                let mut group = conn.query_row(
                    "SELECT id, name, description, created_at, updated_at
                     FROM asset_groups WHERE id = ?1",
                    params![id],
                    row_to_group,
                )?;
                group.asset_ids = group_members(conn, &group.id)?;
                Ok(Some(group))
            })
            .await
    }

    /// 删除资产组（同时清理成员与会话绑定）。
    pub async fn delete_asset_group(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                transaction.execute(
                    "DELETE FROM asset_group_members WHERE group_id = ?1",
                    params![id],
                )?;
                transaction.execute(
                    "DELETE FROM session_asset_groups WHERE group_id = ?1",
                    params![id],
                )?;
                let changed = transaction
                    .execute("DELETE FROM asset_groups WHERE id = ?1", params![id])?;
                transaction.commit()?;
                Ok(changed > 0)
            })
            .await
    }

    /// 用给定资产 id 全量替换资产组成员（去重；资产必须都存在）。
    pub async fn set_asset_group_members(
        &self,
        group_id: &str,
        asset_ids: &[String],
    ) -> Result<Option<AssetGroupRow>> {
        let group_id = group_id.to_string();
        let ids = dedupe_ids(asset_ids);
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                let exists: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM asset_groups WHERE id = ?1",
                    params![group_id],
                    |row| row.get(0),
                )?;
                if exists == 0 {
                    return Ok(None);
                }
                let mut missing = Vec::new();
                for id in &ids {
                    let found: i64 = transaction.query_row(
                        "SELECT COUNT(*) FROM assets WHERE id = ?1",
                        params![id],
                        |row| row.get(0),
                    )?;
                    if found == 0 {
                        missing.push(id.clone());
                    }
                }
                if !missing.is_empty() {
                    return Err(StoreError::Invalid(format!(
                        "资产不存在: {}",
                        missing.join(", ")
                    )));
                }
                transaction.execute(
                    "DELETE FROM asset_group_members WHERE group_id = ?1",
                    params![group_id],
                )?;
                for id in &ids {
                    transaction.execute(
                        "INSERT OR IGNORE INTO asset_group_members(group_id, asset_id, added_at)
                         VALUES (?1, ?2, ?3)",
                        params![group_id, id, now],
                    )?;
                }
                transaction.execute(
                    "UPDATE asset_groups SET updated_at = ?2 WHERE id = ?1",
                    params![group_id, now],
                )?;
                let mut group = transaction.query_row(
                    "SELECT id, name, description, created_at, updated_at
                     FROM asset_groups WHERE id = ?1",
                    params![group_id],
                    row_to_group,
                )?;
                group.asset_ids = group_members(&transaction, &group.id)?;
                transaction.commit()?;
                Ok(Some(group))
            })
            .await
    }

    // ------------------------------------------------------------ 会话绑定资产组

    /// 会话当前绑定的资产组 id（按绑定时间升序）。
    pub async fn list_session_asset_group_ids(&self, session_id: &str) -> Result<Vec<String>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT group_id FROM session_asset_groups
                     WHERE session_id = ?1 ORDER BY created_at ASC, group_id ASC",
                )?;
                let rows = stmt.query_map(params![session_id], |row| row.get::<_, String>(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await
    }

    /// 全量替换会话绑定的资产组（组必须存在）；返回保存后的组 id。
    pub async fn set_session_asset_groups(
        &self,
        session_id: &str,
        group_ids: &[String],
    ) -> Result<Vec<String>> {
        let session_id = session_id.to_string();
        let ids = dedupe_ids(group_ids);
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                let session_exists: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM sessions WHERE id = ?1",
                    params![session_id],
                    |row| row.get(0),
                )?;
                if session_exists == 0 {
                    return Err(StoreError::SessionNotFound(session_id));
                }
                let mut missing = Vec::new();
                for id in &ids {
                    let found: i64 = transaction.query_row(
                        "SELECT COUNT(*) FROM asset_groups WHERE id = ?1",
                        params![id],
                        |row| row.get(0),
                    )?;
                    if found == 0 {
                        missing.push(id.clone());
                    }
                }
                if !missing.is_empty() {
                    return Err(StoreError::Invalid(format!(
                        "资产组不存在: {}",
                        missing.join(", ")
                    )));
                }
                transaction.execute(
                    "DELETE FROM session_asset_groups WHERE session_id = ?1",
                    params![session_id],
                )?;
                for id in &ids {
                    transaction.execute(
                        "INSERT OR IGNORE INTO session_asset_groups(session_id, group_id, created_at)
                         VALUES (?1, ?2, ?3)",
                        params![session_id, id, now],
                    )?;
                }
                transaction.commit()?;
                Ok(ids)
            })
            .await
    }

    // ------------------------------------------------------------ 流量记录（按会话）

    /// 记录一条请求/响应流量索引（原文在 `evidence_id` 指向的内容寻址文件）。
    pub async fn add_traffic_record(&self, input: NewTrafficRecord) -> Result<TrafficRecordRow> {
        if !matches!(input.direction.as_str(), "request" | "response") {
            return Err(StoreError::Invalid(format!(
                "未知流量方向: {}",
                input.direction
            )));
        }
        if input.endpoint.trim().is_empty() || input.evidence_id.trim().is_empty() {
            return Err(StoreError::Invalid(
                "traffic_records 的 endpoint/evidence_id 不能为空".into(),
            ));
        }
        let id = wc_core::ids::new_id("traffic");
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let evidence_exists: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM evidence WHERE id = ?1",
                    params![input.evidence_id],
                    |row| row.get(0),
                )?;
                if evidence_exists == 0 {
                    return Err(StoreError::Invalid(format!(
                        "流量记录引用的证据不存在: {}",
                        input.evidence_id
                    )));
                }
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
            // 会话级资产组绑定/发现授权需要真实会话行（外键与存在性校验）。
            for id in ["s1", "s2", "s3"] {
                conn.execute(
                    "INSERT OR IGNORE INTO sessions(id, title, status, created_at, updated_at)
                     VALUES (?1, NULL, 'idle', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    [id],
                )?;
            }
            Ok(())
        })
        .unwrap();
        SqliteStore::new(db)
    }

    fn new_asset(session: Option<&str>, kind: &str, value: &str) -> NewAsset {
        NewAsset {
            created_session_id: session.map(str::to_string),
            kind: kind.into(),
            value: value.into(),
            label: None,
            attributes_json: None,
            source_tool: None,
            evidence_id: None,
        }
    }

    #[tokio::test]
    async fn upsert_is_global_across_sessions_and_discovers_for_session() {
        let store = store();
        let first = store
            .upsert_asset(NewAsset {
                created_session_id: Some("s1".into()),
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
        assert_eq!(first.created_session_id.as_deref(), Some("s1"));

        // 另一个会话 upsert 同一资产：全局去重复用同一 id，并自动授权给 s2。
        let second = store
            .upsert_asset(NewAsset {
                created_session_id: Some("s2".into()),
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
        assert_eq!(
            second.created_session_id.as_deref(),
            Some("s1"),
            "保留首次来源"
        );

        // 资产库全局只有一条
        assert_eq!(
            store.list_assets(Some("domain"), 0).await.unwrap().len(),
            1
        );
        // s1 与 s2 都通过“本会话发现”被授权
        assert_eq!(
            store.list_session_assets("s1", None, 0).await.unwrap().len(),
            1
        );
        assert_eq!(
            store.list_session_assets("s2", None, 0).await.unwrap().len(),
            1
        );
        // 未接触过该资产的会话看不到
        assert!(
            store
                .list_session_assets("s3", None, 0)
                .await
                .unwrap()
                .is_empty()
        );

        assert!(
            store
                .upsert_asset(new_asset(None, "bogus", "x"))
                .await
                .is_err()
        );

        // 事实挂资产（任意会话可添加，session_id 仅记来源）
        let fact = store
            .add_asset_fact(NewAssetFact {
                session_id: "s3".into(),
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
        assert!(
            store
                .add_asset_fact(NewAssetFact {
                    session_id: "s1".into(),
                    asset_id: "asset_missing".into(),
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
    async fn asset_groups_bind_to_session_to_authorize_assets() {
        let store = store();
        let a = store
            .upsert_asset(new_asset(None, "ip", "10.0.0.1"))
            .await
            .unwrap();
        let b = store
            .upsert_asset(new_asset(None, "service", "10.0.0.1:22"))
            .await
            .unwrap();
        let discovered = store
            .upsert_asset(new_asset(Some("s1"), "service", "10.0.0.1:8080"))
            .await
            .unwrap();

        // 资产库手工登记的资产（无会话）在未绑定组时对会话不可见；只看到本会话发现的
        let before = store.list_session_assets("s1", None, 0).await.unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].id, discovered.id);

        let group = store
            .create_asset_group(NewAssetGroup {
                name: " 内网目标 ".into(),
                description: "10.0.0.0/24 核心资产".into(),
            })
            .await
            .unwrap();
        assert_eq!(group.name, "内网目标");
        assert!(
            store
                .create_asset_group(NewAssetGroup {
                    name: "内网目标".into(),
                    description: String::new(),
                })
                .await
                .is_err(),
            "组名唯一"
        );
        let updated = store
            .set_asset_group_members(&group.id, &[a.id.clone(), b.id.clone(), a.id.clone()])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.asset_ids, vec![a.id.clone(), b.id.clone()]);
        assert!(
            store
                .set_asset_group_members(&group.id, &["asset_missing".into()])
                .await
                .is_err()
        );

        // 绑定后：授权 = 组内 ∪ 发现
        store
            .set_session_asset_groups("s1", std::slice::from_ref(&group.id))
            .await
            .unwrap();
        let authorized = store.list_session_assets("s1", None, 0).await.unwrap();
        assert_eq!(authorized.len(), 3);
        // 另一个会话绑定同一组只看到组内资产（不含 s1 的发现）
        store
            .set_session_asset_groups("s2", std::slice::from_ref(&group.id))
            .await
            .unwrap();
        let other = store.list_session_assets("s2", None, 0).await.unwrap();
        assert_eq!(other.len(), 2);

        // 改成员后授权随之变化
        store
            .set_asset_group_members(&group.id, std::slice::from_ref(&a.id))
            .await
            .unwrap();
        let after = store.list_session_assets("s2", None, 0).await.unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, a.id);

        // 改名重名拒绝；删除组同时清绑定和成员
        let other_group = store
            .create_asset_group(NewAssetGroup {
                name: "外部资产".into(),
                description: String::new(),
            })
            .await
            .unwrap();
        assert!(
            store
                .update_asset_group(&other_group.id, Some("内网目标".into()), None)
                .await
                .is_err()
        );
        let renamed = store
            .update_asset_group(&group.id, Some("核心内网".into()), Some("改名".into()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(renamed.name, "核心内网");
        assert_eq!(renamed.description, "改名");
        assert!(store.delete_asset_group(&group.id).await.unwrap());
        assert!(store.get_asset_group(&group.id).await.unwrap().is_none());
        assert!(
            store
                .list_session_asset_group_ids("s1")
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.list_session_assets("s1", None, 0).await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn asset_update_and_delete_cascade_across_sessions() {
        let store = store();
        let asset = store
            .upsert_asset(new_asset(None, "endpoint", "https://example.com/admin"))
            .await
            .unwrap();
        let fact = store
            .add_asset_fact(NewAssetFact {
                session_id: "s1".into(),
                asset_id: asset.id.clone(),
                fact_type: "fingerprint".into(),
                value: "nginx/1.24".into(),
                evidence_id: None,
                source_tool: None,
            })
            .await
            .unwrap();
        store
            .add_exploration_anchor(crate::exploration::NewExplorationAnchor {
                session_id: "s1".into(),
                node_type: "node".into(),
                node_id: "T1".into(),
                asset_id: asset.id.clone(),
            })
            .await
            .unwrap();
        store
            .add_exploration_anchor(crate::exploration::NewExplorationAnchor {
                session_id: "s2".into(),
                node_type: "node".into(),
                node_id: "T9".into(),
                asset_id: asset.id.clone(),
            })
            .await
            .unwrap();
        store
            .add_exploration_edge(crate::exploration::NewExplorationEdge {
                session_id: "s1".into(),
                src_type: "fact".into(),
                src_id: "efact_1".into(),
                rel: "covers".into(),
                dst_type: "asset".into(),
                dst_id: asset.id.clone(),
            })
            .await
            .unwrap();
        let efact = store
            .add_exploration_fact(crate::exploration::NewExplorationFact {
                session_id: "s1".into(),
                run_id: None,
                node_key: Some("T1".into()),
                kind: "fact".into(),
                fact_type: "result".into(),
                content: "管理后台暴露".into(),
                asset_ids: vec![asset.id.clone(), "asset_other".into()],
                evidence_ids: vec![],
                source: "executor".into(),
            })
            .await
            .unwrap();

        let updated = store
            .update_asset(
                &asset.id,
                Some("管理后台".into()),
                Some(r#"{"owner":"ops"}"#.into()),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.label, "管理后台");

        assert!(store.delete_asset_fact(&asset.id, &fact.id).await.unwrap());
        assert!(store.list_asset_facts(&asset.id).await.unwrap().is_empty());
        assert!(
            !store
                .delete_asset_fact(&asset.id, "afact_missing")
                .await
                .unwrap()
        );

        assert!(store.delete_asset(&asset.id).await.unwrap());
        assert!(store.get_asset(&asset.id).await.unwrap().is_none());
        assert!(
            store
                .list_exploration_anchors("s1")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .list_exploration_anchors("s2")
                .await
                .unwrap()
                .is_empty(),
            "删除全局资产要清理所有会话的锚点"
        );
        assert!(
            store
                .list_exploration_edges("s1", 0)
                .await
                .unwrap()
                .is_empty()
        );
        let facts = store.list_exploration_facts("s1", 0).await.unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].id, efact.id);
        assert_eq!(facts[0].asset_ids, vec!["asset_other".to_string()]);
        assert!(!store.delete_asset(&asset.id).await.unwrap());
    }

    #[tokio::test]
    async fn single_ip_and_cidr_are_independent_assets_and_url_case_preserved() {
        let store = store();
        // 单 IP 与网段各自独立资产行，不再互相复用
        let cidr = store
            .upsert_asset(new_asset(Some("s1"), "ip", "192.168.1.0/24"))
            .await
            .unwrap();
        assert_eq!(cidr.value, "192.168.1.0/24");
        let target = store
            .upsert_asset(new_asset(Some("s2"), "ip", "192.168.1.16"))
            .await
            .unwrap();
        assert_ne!(target.id, cidr.id, "单 IP 与网段独立");
        assert_eq!(target.value, "192.168.1.16");
        assert_eq!(store.list_assets(Some("ip"), 0).await.unwrap().len(), 2);
        // 规范化：主机位清零 / 非法值
        let normalized = store
            .upsert_asset(new_asset(None, "ip", "192.168.5.7/24"))
            .await
            .unwrap();
        assert_eq!(normalized.value, "192.168.5.0/24");
        assert!(store.upsert_asset(new_asset(None, "ip", "not-an-ip")).await.is_err());
        assert!(store.upsert_asset(new_asset(None, "ip", "192.168.1.0/33")).await.is_err());
        // endpoint 仅小写 scheme/host，path/query 大小写原样保留
        let endpoint = store
            .upsert_asset(new_asset(None, "endpoint", "HTTPS://Example.COM/Api/Order?UserId=1"))
            .await
            .unwrap();
        assert_eq!(endpoint.value, "https://example.com/Api/Order?UserId=1");
    }

    #[tokio::test]
    async fn traffic_records_store_and_query() {
        let store = store();
        let dir = tempfile::tempdir().unwrap();
        let evidence = store
            .write_evidence(
                dir.path(),
                crate::NewEvidence {
                    session_id: "s1".into(),
                    run_id: Some("r_1".into()),
                    tool_call_id: Some("tc_1".into()),
                    node_key: None,
                    kind: "traffic".into(),
                    bytes: b"response body".to_vec(),
                    mime: Some("text/plain".into()),
                    meta_json: None,
                },
            )
            .await
            .unwrap();
        let row = store
            .add_traffic_record(NewTrafficRecord {
                session_id: "s1".into(),
                run_id: Some("r_1".into()),
                tool_call_id: Some("tc_1".into()),
                direction: "response".into(),
                endpoint: "https://example.com/api".into(),
                status_code: Some(200),
                evidence_id: evidence.id.clone(),
                meta_json: Some(r#"{"method":"GET"}"#.into()),
            })
            .await
            .unwrap();
        assert_eq!(row.status_code, Some(200));
        let rows = store.list_traffic_records("s1", 0).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].evidence_id, evidence.id);
        // 非法方向与不存在的证据都要拒绝
        assert!(
            store
                .add_traffic_record(NewTrafficRecord {
                    session_id: "s1".into(),
                    run_id: None,
                    tool_call_id: None,
                    direction: "invalid".into(),
                    endpoint: "https://example.com".into(),
                    status_code: None,
                    evidence_id: evidence.id.clone(),
                    meta_json: None,
                })
                .await
                .is_err()
        );
        assert!(
            store
                .add_traffic_record(NewTrafficRecord {
                    session_id: "s1".into(),
                    run_id: None,
                    tool_call_id: None,
                    direction: "request".into(),
                    endpoint: "https://example.com".into(),
                    status_code: None,
                    evidence_id: "ev_missing".into(),
                    meta_json: None,
                })
                .await
                .is_err()
        );
    }
}
