//! 记忆存储（M5，§6.1 `memory_entries` 表）：三层（session / daily / long_term）的统一 CRUD。
//!
//! 表在 `0001_init.sql` 里已存在，无需迁移。语义约束（一条事实只住一个库）由服务层用
//! [`normalize_memory_text`] + [`SqliteStore::find_similar_memory`] 实现，这里只提供原子读写。

use rusqlite::{OptionalExtension, params};

use crate::{Result, SqliteStore};

/// 一行记忆（对应 `memory_entries`）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemoryRow {
    pub id: String,
    /// `session` / `daily` / `long_term`
    pub scope: String,
    pub session_id: Option<String>,
    pub day: Option<String>,
    pub layer: Option<String>,
    pub kind: String,
    pub text: String,
    pub entity: Option<String>,
    pub aliases_json: Option<String>,
    pub relation_json: Option<String>,
    /// `candidate` / `accepted` / `rejected`
    pub status: String,
    pub source_json: Option<String>,
    #[serde(default)]
    pub asset_ids_json: String,
    #[serde(default)]
    pub evidence_ids_json: String,
    #[serde(default)]
    pub scope_key: String,
    #[serde(default)]
    pub valid_until: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// 新建一行记忆。
#[derive(Debug, Clone)]
pub struct NewMemory {
    pub id: String,
    pub scope: String,
    pub session_id: Option<String>,
    pub day: Option<String>,
    pub layer: Option<String>,
    pub kind: String,
    pub text: String,
    pub entity: Option<String>,
    pub aliases_json: Option<String>,
    pub relation_json: Option<String>,
    pub status: String,
    pub source_json: Option<String>,
    pub asset_ids_json: String,
    pub evidence_ids_json: String,
    pub scope_key: String,
    pub valid_until: Option<String>,
}

/// 列表过滤条件。
#[derive(Debug, Clone, Default)]
pub struct MemoryFilter {
    pub scope: Option<String>,
    pub status: Option<String>,
    pub session_id: Option<String>,
    pub day: Option<String>,
    pub kind: Option<String>,
    /// 文本/实体模糊搜索（`LIKE %q%`）。
    pub query: Option<String>,
    pub limit: usize,
}

/// 去重用的文本标准化：去首尾空白、折叠内部空白、小写。
/// 取规范化文本的首个词做 SQL LIKE 预筛模式（避免全表拉进 Rust 精排）。
fn first_token_pattern(normalized: &str) -> Option<String> {
    let token = normalized.split_whitespace().next()?;
    if token.chars().count() < 2 {
        return None;
    }
    let token: String = token.chars().take(40).collect();
    Some(format!(
        "%{}%",
        token
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    ))
}

pub fn normalize_memory_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

impl SqliteStore {
    /// 插入一行记忆。
    pub async fn insert_memory(&self, input: NewMemory) -> Result<MemoryRow> {
        let now = wc_core::clock::now_rfc3339();
        let row = MemoryRow {
            id: input.id,
            scope: input.scope,
            session_id: input.session_id,
            day: input.day,
            layer: input.layer,
            kind: input.kind,
            text: input.text,
            entity: input.entity,
            aliases_json: input.aliases_json,
            relation_json: input.relation_json,
            status: input.status,
            source_json: input.source_json,
            asset_ids_json: input.asset_ids_json,
            evidence_ids_json: input.evidence_ids_json,
            scope_key: input.scope_key,
            valid_until: input.valid_until,
            created_at: now.clone(),
            updated_at: now,
        };
        let cloned = row.clone();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO memory_entries(id, scope, session_id, day, layer, kind, text, entity, aliases_json, relation_json, status, source_json, asset_ids_json, evidence_ids_json, scope_key, valid_until, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
                    params![
                        cloned.id,
                        cloned.scope,
                        cloned.session_id,
                        cloned.day,
                        cloned.layer,
                        cloned.kind,
                        cloned.text,
                        cloned.entity,
                        cloned.aliases_json,
                        cloned.relation_json,
                        cloned.status,
                        cloned.source_json,
                        cloned.asset_ids_json,
                        cloned.evidence_ids_json,
                        cloned.scope_key,
                        cloned.valid_until,
                        cloned.created_at,
                        cloned.updated_at
                    ],
                )?;
                Ok(())
            })
            .await?;
        Ok(row)
    }

    /// 按条件列记忆（新的在前）。
    pub async fn list_memory(&self, filter: MemoryFilter) -> Result<Vec<MemoryRow>> {
        let limit = if filter.limit == 0 {
            200
        } else {
            filter.limit.min(1000)
        } as i64;
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT id, scope, session_id, day, layer, kind, text, entity, aliases_json, relation_json, status, source_json, asset_ids_json, evidence_ids_json, scope_key, valid_until, created_at, updated_at
                     FROM memory_entries
                     WHERE (?1 IS NULL OR scope = ?1)
                       AND (?2 IS NULL OR status = ?2)
                       AND (?3 IS NULL OR session_id = ?3)
                       AND (?4 IS NULL OR day = ?4)
                       AND (?5 IS NULL OR kind = ?5)
                       AND (?6 IS NULL OR text LIKE ?6 ESCAPE '\\' OR IFNULL(entity, '') LIKE ?6 ESCAPE '\\' OR IFNULL(aliases_json, '') LIKE ?6 ESCAPE '\\')
                     ORDER BY updated_at DESC, id DESC
                     LIMIT ?7",
                )?;
                let query_pattern = filter.query.as_ref().map(|q| {
                    format!(
                        "%{}%",
                        q.replace('\\', "\\\\")
                            .replace('%', "\\%")
                            .replace('_', "\\_")
                    )
                });
                let rows = statement.query_map(
                    params![
                        filter.scope,
                        filter.status,
                        filter.session_id,
                        filter.day,
                        filter.kind,
                        query_pattern,
                        limit
                    ],
                    row_to_memory,
                )?;
                let mut list = Vec::new();
                for row in rows {
                    list.push(row?);
                }
                Ok(list)
            })
            .await
    }

    /// 取一行记忆。
    pub async fn get_memory(&self, id: &str) -> Result<Option<MemoryRow>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT id, scope, session_id, day, layer, kind, text, entity, aliases_json, relation_json, status, source_json, asset_ids_json, evidence_ids_json, scope_key, valid_until, created_at, updated_at
                         FROM memory_entries WHERE id = ?1",
                        params![id],
                        row_to_memory,
                    )
                    .optional()?)
            })
            .await
    }

    /// 找「同一句」（标准化后相同）且未 rejected 的条目；`exclude_id` 排除自己。
    pub async fn find_similar_memory(
        &self,
        normalized_text: &str,
        exclude_id: Option<&str>,
    ) -> Result<Vec<MemoryRow>> {
        let normalized = normalized_text.to_string();
        let exclude = exclude_id.map(str::to_string);
        self.db()
            .run(move |conn| {
                let pattern = first_token_pattern(&normalized);
                let mut statement = conn.prepare(
                    "SELECT id, scope, session_id, day, layer, kind, text, entity, aliases_json, relation_json, status, source_json, asset_ids_json, evidence_ids_json, scope_key, valid_until, created_at, updated_at
                     FROM memory_entries WHERE status != 'rejected'
                       AND (?1 IS NULL OR lower(text) LIKE ?1 ESCAPE '\\')",
                )?;
                let rows = statement.query_map(params![pattern], row_to_memory)?;
                let mut hits = Vec::new();
                for row in rows {
                    let row = row?;
                    if exclude.as_deref() == Some(row.id.as_str()) {
                        continue;
                    }
                    if row.kind.ends_with("_summary") {
                        continue; // 摘要行不是事实，不参与去重
                    }
                    if normalize_memory_text(&row.text) == normalized {
                        hits.push(row);
                    }
                }
                Ok(hits)
            })
            .await
    }

    /// 找最近被拒绝过的同一句（TTL 内不再重复抽为候选）；`min_updated_ms` 为截止时间。
    pub async fn find_rejected_similar_memory(
        &self,
        normalized_text: &str,
        min_updated_ms: u64,
    ) -> Result<Option<MemoryRow>> {
        let normalized = normalized_text.to_string();
        self.db()
            .run(move |conn| {
                let pattern = first_token_pattern(&normalized);
                let mut statement = conn.prepare(
                    "SELECT id, scope, session_id, day, layer, kind, text, entity, aliases_json, relation_json, status, source_json, asset_ids_json, evidence_ids_json, scope_key, valid_until, created_at, updated_at
                     FROM memory_entries WHERE status = 'rejected'
                       AND (?1 IS NULL OR lower(text) LIKE ?1 ESCAPE '\\')
                     ORDER BY updated_at DESC",
                )?;
                let rows = statement.query_map(params![pattern], row_to_memory)?;
                for row in rows {
                    let row = row?;
                    if row.kind.ends_with("_summary") {
                        continue;
                    }
                    if let Some(updated) = wc_core::clock::parse_rfc3339_ms(&row.updated_at)
                        && updated < min_updated_ms
                    {
                        continue;
                    }
                    if normalize_memory_text(&row.text) == normalized {
                        return Ok(Some(row));
                    }
                }
                Ok(None)
            })
            .await
    }

    /// 更新条目正文/类型/实体字段（不改 scope）。
    #[allow(clippy::too_many_arguments)]
    pub async fn update_memory_content(
        &self,
        id: &str,
        text: &str,
        kind: &str,
        entity: Option<&str>,
        aliases_json: Option<&str>,
        relation_json: Option<&str>,
        status: &str,
    ) -> Result<bool> {
        let id = id.to_string();
        let text = text.to_string();
        let kind = kind.to_string();
        let entity = entity.map(str::to_string);
        let aliases_json = aliases_json.map(str::to_string);
        let relation_json = relation_json.map(str::to_string);
        let status = status.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE memory_entries
                     SET text = ?2, kind = ?3, entity = ?4, aliases_json = ?5, relation_json = ?6, status = ?7, updated_at = ?8
                     WHERE id = ?1",
                    params![id, text, kind, entity, aliases_json, relation_json, status, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// 只改状态（accept / reject）。
    pub async fn set_memory_status(&self, id: &str, status: &str) -> Result<bool> {
        let id = id.to_string();
        let status = status.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE memory_entries SET status = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, status, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// 换库（改 scope / session_id / day / status）。
    pub async fn move_memory(
        &self,
        id: &str,
        scope: &str,
        session_id: Option<&str>,
        day: Option<&str>,
        status: &str,
    ) -> Result<bool> {
        let id = id.to_string();
        let scope = scope.to_string();
        let session_id = session_id.map(str::to_string);
        let day = day.map(str::to_string);
        let status = status.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE memory_entries
                     SET scope = ?2, session_id = ?3, day = ?4, status = ?5, updated_at = ?6
                     WHERE id = ?1",
                    params![id, scope, session_id, day, status, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// 删除一行记忆。
    pub async fn delete_memory(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let changed =
                    conn.execute("DELETE FROM memory_entries WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    /// 写入 L1 会话摘要（同 session 只留一行；单事务 upsert，`text` 为完整摘要）。
    pub async fn upsert_session_summary(
        &self,
        session_id: &str,
        day: &str,
        text: &str,
        source_json: Option<&str>,
    ) -> Result<MemoryRow> {
        let session_id = session_id.to_string();
        let day = day.to_string();
        let text = text.to_string();
        let source_json = source_json.map(str::to_string);
        let new_id = wc_core::ids::new_id("mem");
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                let existing: Option<String> = transaction
                    .query_row(
                        "SELECT id FROM memory_entries
                         WHERE scope = 'session' AND session_id = ?1 AND kind = 'session_summary'
                         LIMIT 1",
                        params![session_id],
                        |row| row.get(0),
                    )
                    .ok();
                let id = match existing {
                    Some(existing) => {
                        transaction.execute(
                            "UPDATE memory_entries SET text = ?2, status = 'accepted',
                                    day = COALESCE(?3, day), updated_at = ?4
                             WHERE id = ?1",
                            params![existing, text, day, now],
                        )?;
                        existing
                    }
                    None => {
                        transaction.execute(
                            "INSERT INTO memory_entries(id, scope, session_id, day, layer, kind, text,
                                                        entity, aliases_json, relation_json, status,
                                                        source_json, created_at, updated_at)
                             VALUES (?1, 'session', ?2, ?3, 'l1', 'session_summary', ?4, NULL, NULL, NULL,
                                     'accepted', ?5, ?6, ?6)",
                            params![
                                new_id,
                                session_id,
                                day,
                                text,
                                source_json.unwrap_or_else(|| "{}".into()),
                                now
                            ],
                        )?;
                        new_id
                    }
                };
                let row = transaction.query_row(
                    "SELECT id, scope, session_id, day, layer, kind, text, entity, aliases_json, relation_json, status, source_json, asset_ids_json, evidence_ids_json, scope_key, valid_until, created_at, updated_at
                     FROM memory_entries WHERE id = ?1",
                    params![id],
                    row_to_memory,
                )?;
                transaction.commit()?;
                Ok(row)
            })
            .await
    }

    /// 记录一条记忆抽取器决定不记的内容（0.1.1 审计留痕）。
    pub async fn insert_memory_skip(
        &self,
        session_id: &str,
        run_id: Option<&str>,
        what: &str,
        reason: &str,
    ) -> Result<()> {
        let id = wc_core::ids::new_id("skip");
        let now = wc_core::clock::now_rfc3339();
        let session_id = session_id.to_string();
        let run_id = run_id.map(str::to_string);
        let what = what.to_string();
        let reason = reason.to_string();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO memory_skips(id, session_id, run_id, what, reason, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![id, session_id, run_id, what, reason, now],
                )?;
                Ok(())
            })
            .await
    }

    /// 合并写入 L2 日摘要（同 day 只留一行；按行去重合并）。
    pub async fn upsert_daily_summary(
        &self,
        day: &str,
        incoming_lines: &str,
        source_json: Option<&str>,
    ) -> Result<MemoryRow> {
        let existing = self
            .list_memory(MemoryFilter {
                scope: Some("daily".into()),
                day: Some(day.to_string()),
                kind: Some("daily_summary".into()),
                limit: 1,
                ..Default::default()
            })
            .await?
            .into_iter()
            .next();
        if let Some(row) = existing {
            let merged = merge_summary_lines(&row.text, incoming_lines);
            let _ = self
                .update_memory_content(
                    &row.id,
                    &merged,
                    "daily_summary",
                    None,
                    None,
                    None,
                    "accepted",
                )
                .await?;
            let mut updated = row;
            updated.text = merged;
            updated.status = "accepted".to_string();
            return Ok(updated);
        }
        self.insert_memory(NewMemory {
            id: wc_core::ids::new_id("mem"),
            scope: "daily".into(),
            session_id: None,
            day: Some(day.to_string()),
            layer: Some("l2".into()),
            kind: "daily_summary".into(),
            text: incoming_lines.to_string(),
            entity: None,
            aliases_json: None,
            relation_json: None,
            status: "accepted".into(),
            source_json: source_json
                .map(str::to_string)
                .or_else(|| Some("{}".into())),
            asset_ids_json: "[]".into(),
            evidence_ids_json: "[]".into(),
            scope_key: String::new(),
            valid_until: None,
        })
        .await
    }

    /// 记录一次记忆召回注入（0.2.0）。
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_memory_recall(
        &self,
        id: &str,
        session_id: &str,
        run_id: Option<&str>,
        query: &str,
        injected_ids_json: &str,
        candidates_count: usize,
        injected_count: usize,
        block_tokens: usize,
    ) -> Result<()> {
        let now = wc_core::clock::now_rfc3339();
        let id = id.to_string();
        let session_id = session_id.to_string();
        let run_id = run_id.map(str::to_string);
        let query = query.to_string();
        let injected_ids_json = injected_ids_json.to_string();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO memory_recalls(id, session_id, run_id, query, injected_ids_json, candidates_count, injected_count, block_tokens, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        id,
                        session_id,
                        run_id,
                        query,
                        injected_ids_json,
                        candidates_count as i64,
                        injected_count as i64,
                        block_tokens as i64,
                        now
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// 列最近召回记录（可按会话过滤；新的在前）。
    pub async fn list_memory_recalls(
        &self,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MemoryRecallRow>> {
        let session = session_id.map(str::to_string);
        let limit = limit.clamp(1, 500) as i64;
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT id, session_id, run_id, query, injected_ids_json, candidates_count, injected_count, block_tokens, created_at
                     FROM memory_recalls
                     WHERE (?1 IS NULL OR session_id = ?1)
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?2",
                )?;
                let rows = statement.query_map(params![session, limit], |row| {
                    Ok(MemoryRecallRow {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        run_id: row.get(2)?,
                        query: row.get(3)?,
                        injected_ids_json: row.get(4)?,
                        candidates_count: row.get(5)?,
                        injected_count: row.get(6)?,
                        block_tokens: row.get(7)?,
                        created_at: row.get(8)?,
                    })
                })?;
                let mut list = Vec::new();
                for row in rows {
                    list.push(row?);
                }
                Ok(list)
            })
            .await
    }

    /// 清理召回记录：删 `cutoff` 之前的 + 只保留最新 `keep` 条；返回删除条数。
    pub async fn trim_memory_recalls(&self, keep: usize, cutoff: &str) -> Result<usize> {
        let cutoff = cutoff.to_string();
        let keep = keep as i64;
        self.db()
            .run(move |conn| {
                let mut deleted = conn.execute(
                    "DELETE FROM memory_recalls WHERE created_at < ?1",
                    params![cutoff],
                )?;
                deleted += conn.execute(
                    "DELETE FROM memory_recalls WHERE id NOT IN (
                         SELECT id FROM memory_recalls ORDER BY created_at DESC, id DESC LIMIT ?1
                     )",
                    params![keep],
                )?;
                Ok(deleted)
            })
            .await
    }

    /// 把 `before` 之前未审阅的长期候选归档为 rejected（0.2.0；保留数据，`source_json` 标记原因）。
    pub async fn expire_candidate_memories(&self, before: &str, now: &str) -> Result<usize> {
        let before = before.to_string();
        let now = now.to_string();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE memory_entries
                     SET status = 'rejected',
                         updated_at = ?2,
                         source_json = CASE
                             WHEN source_json IS NULL OR source_json = '' THEN '{\"expired_reason\":\"candidate_ttl\"}'
                             ELSE json_set(source_json, '$.expired_reason', 'candidate_ttl')
                         END
                     WHERE scope = 'long_term' AND status = 'candidate' AND updated_at < ?1",
                    params![before, now],
                )?;
                Ok(changed)
            })
            .await
    }
}

/// 一次召回注入记录（对应 `memory_recalls` 一行）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemoryRecallRow {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub query: String,
    pub injected_ids_json: String,
    pub candidates_count: i64,
    pub injected_count: i64,
    pub block_tokens: i64,
    pub created_at: String,
}

/// 按行去重合并（保序）。
pub fn merge_summary_lines(existing: &str, incoming: &str) -> String {
    let mut lines: Vec<String> = existing
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    for line in incoming.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !lines.iter().any(|item| item == line) {
            lines.push(line.to_string());
        }
    }
    lines.join("\n")
}

fn row_to_memory(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRow> {
    Ok(MemoryRow {
        id: row.get(0)?,
        scope: row.get(1)?,
        session_id: row.get(2)?,
        day: row.get(3)?,
        layer: row.get(4)?,
        kind: row.get(5)?,
        text: row.get(6)?,
        entity: row.get(7)?,
        aliases_json: row.get(8)?,
        relation_json: row.get(9)?,
        status: row.get(10)?,
        source_json: row.get(11)?,
        asset_ids_json: row.get(12)?,
        evidence_ids_json: row.get(13)?,
        scope_key: row.get(14)?,
        valid_until: row.get(15)?,
        created_at: row.get(16)?,
        updated_at: row.get(17)?,
    })
}
