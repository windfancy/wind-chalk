//! 记忆服务（M5，§5.8）：`memory_entries` 的 SQLite 适配器 + 「一条事实只住一个库」不变式。
//!
//! 不变式（沿用 wind-pi 已修过的语义）：
//! - 同一句（标准化后相同、未 rejected）只能住在一个库（scope：session / daily / long_term）；
//! - `remember` / `accept` / `edit` 碰到另一库已有同一句 → 拒绝并提示用 `move` 换库；
//! - `move` 撞上目标库同一条 → 拒绝，要人先决定删除哪份；
//! - `accept` / `move` / `edit` 把条目转回草稿时统一走 `MemoryEntry::draft()` 的语义（status → candidate）。

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use wc_agent::memory::{
    MemoryEntry, MemoryKind, MemoryScope, MemoryStore, MemoryWrite, RecallRecord, Relation,
    SourceRef,
};
use wc_core::{ApiError, ErrorCode};
use wc_store::{MemoryFilter, MemoryRow, NewMemory, SqliteStore, memory::normalize_memory_text};

/// `memory_entries` 行 → 领域条目。
pub fn entry_from_row(row: MemoryRow) -> MemoryEntry {
    MemoryEntry {
        id: row.id,
        scope: MemoryScope::parse(&row.scope).unwrap_or(MemoryScope::LongTerm),
        session_id: row.session_id,
        day: row.day,
        kind: MemoryKind::parse(&row.kind),
        text: row.text,
        entity: row.entity,
        aliases: row
            .aliases_json
            .as_deref()
            .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
            .unwrap_or_default(),
        relation: row
            .relation_json
            .as_deref()
            .and_then(|text| serde_json::from_str::<Relation>(text).ok()),
        status: row.status,
        asset_ids: serde_json::from_str::<Vec<String>>(&row.asset_ids_json).unwrap_or_default(),
        evidence_ids: serde_json::from_str::<Vec<String>>(&row.evidence_ids_json)
            .unwrap_or_default(),
        scope_key: row.scope_key,
        valid_until: row.valid_until.filter(|s| !s.is_empty()),
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

/// 领域条目 → 待写入行。
pub fn new_memory_from_entry(entry: &MemoryEntry, layer: &str) -> NewMemory {
    NewMemory {
        id: entry.id.clone(),
        scope: entry.scope.as_str().to_string(),
        session_id: entry.session_id.clone(),
        day: entry.day.clone(),
        layer: Some(layer.to_string()),
        kind: entry.kind.as_str().to_string(),
        text: entry.text.clone(),
        entity: entry.entity.clone(),
        aliases_json: (!entry.aliases.is_empty())
            .then(|| serde_json::to_string(&entry.aliases).unwrap_or_else(|_| "[]".to_string())),
        relation_json: entry
            .relation
            .as_ref()
            .and_then(|relation| serde_json::to_string(relation).ok()),
        status: entry.status.clone(),
        source_json: Some(json!({ "kind": "extract" }).to_string()),
        asset_ids_json: serde_json::to_string(&entry.asset_ids).unwrap_or_else(|_| "[]".to_string()),
        evidence_ids_json: serde_json::to_string(&entry.evidence_ids)
            .unwrap_or_else(|_| "[]".to_string()),
        scope_key: entry.scope_key.clone(),
        valid_until: entry.valid_until.clone(),
    }
}

/// 今天的日期（`YYYY-MM-DD`，UTC）。
pub fn today() -> String {
    let now = wc_core::clock::now_rfc3339();
    now.get(..10).unwrap_or("").to_string()
}

/// 返回 `day` 往前 `n` 天的 `YYYY-MM-DD` 字符串（当日历字段非法时返回 None）。
fn days_ago(day: &str, n: i64) -> Option<String> {
    let parts: Vec<i64> = day
        .split('-')
        .map(|p| p.parse().ok())
        .collect::<Option<Vec<_>>>()?;
    if parts.len() != 3 {
        return None;
    }
    let (y, m, d) = (parts[0], parts[1], parts[2]);
    // 用 civil-date 天数序号换算，避免引入 chrono 依赖。
    let days_from_civil = |y: i64, m: i64, d: i64| -> i64 {
        let y = y - if m <= 2 { 1 } else { 0 };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = m + if m > 2 { -3 } else { 9 };
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146097 + doe - 719468
    };
    let civil_from_days = |z: i64| -> (i64, i64, i64) {
        let z = z + 719468;
        let era = if z >= 0 { z } else { z - 146096 } / 146097;
        let doe = z - era * 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = mp + if mp < 10 { 3 } else { -9 };
        (y + if m <= 2 { 1 } else { 0 }, m, d)
    };
    let (y, m, d) = civil_from_days(days_from_civil(y, m, d) - n);
    Some(format!("{y:04}-{m:02}-{d:02}"))
}

/// SQLite 记忆存储（给 agent 的 `MemoryStore`）。
pub struct SqliteMemoryStore {
    store: Arc<SqliteStore>,
    rejected_ttl_days: i64,
    scope_key: String,
    scope_isolated: bool,
}

impl SqliteMemoryStore {
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self {
            store,
            rejected_ttl_days: 30,
            scope_key: String::new(),
            scope_isolated: true,
        }
    }

    /// 设置拒绝候选的静默天数（`memory.rejected_ttl_days`，0 = 不记住拒绝）。
    pub fn with_rejected_ttl_days(mut self, days: i64) -> Self {
        self.rejected_ttl_days = days.max(0);
        self
    }

    /// 设置会话授权范围标签与隔离开关（经验召回按授权范围过滤）。
    pub fn with_scope(mut self, scope_key: impl Into<String>, isolated: bool) -> Self {
        self.scope_key = scope_key.into();
        self.scope_isolated = isolated;
        self
    }
}

#[async_trait]
impl MemoryStore for SqliteMemoryStore {
    async fn recall(&self, session_id: &str, day: &str) -> Result<Vec<MemoryEntry>, String> {
        let mut entries = Vec::new();
        // L1：本会话摘要
        let l1 = self
            .store
            .list_memory(MemoryFilter {
                scope: Some("session".into()),
                status: Some("accepted".into()),
                session_id: Some(session_id.to_string()),
                limit: 5,
                ..Default::default()
            })
            .await
            .map_err(|error| error.to_string())?;
        entries.extend(l1.into_iter().map(entry_from_row));
        // L2：最近 3 天（含今天）的日摘要。0.1.1：按 day 过滤，避免拿任意旧摘要。
        let mut l2 = self
            .store
            .list_memory(MemoryFilter {
                scope: Some("daily".into()),
                status: Some("accepted".into()),
                limit: 3,
                ..Default::default()
            })
            .await
            .map_err(|error| error.to_string())?;
        if !day.is_empty()
            && let Some(cutoff) = days_ago(day, 2)
        {
            l2.retain(|row| row.day.as_deref().is_some_and(|d| d >= cutoff.as_str()));
        }
        entries.extend(l2.into_iter().map(entry_from_row));
        // L3：已接受的长期条目
        let l3 = self
            .store
            .list_memory(MemoryFilter {
                scope: Some("long_term".into()),
                status: Some("accepted".into()),
                limit: 100,
                ..Default::default()
            })
            .await
            .map_err(|error| error.to_string())?;
        // 方案 B：L3 只召回经验层（经验/约定/习惯），并按授权范围隔离；
        // 资产/端点/CVE/证据等结构化事实由探索图承载，不在此重复。
        // 过期经验（valid_until 早于当天）不召回。
        let today = wc_core::clock::local_day_string();
        let l3: Vec<MemoryEntry> = l3
            .into_iter()
            .map(entry_from_row)
            .filter(|entry| {
                matches!(
                    entry.kind,
                    MemoryKind::Experience | MemoryKind::Convention | MemoryKind::Habit
                ) && !wc_agent::memory::is_expired(entry, &today)
                    && (!self.scope_isolated
                        || self.scope_key.is_empty()
                        || entry.scope_key.is_empty()
                        || entry.scope_key == self.scope_key)
            })
            .collect();
        entries.extend(l3);
        Ok(entries)
    }

    async fn add_candidate(&self, entry: MemoryEntry) -> Result<MemoryWrite, String> {
        let normalized = normalize_memory_text(&entry.text);
        let similar = self
            .store
            .find_similar_memory(&normalized, None)
            .await
            .map_err(|error| error.to_string())?;
        if let Some(row) = similar.iter().find(|row| row.scope == entry.scope.as_str()) {
            return Ok(MemoryWrite::Duplicate { id: row.id.clone() });
        }
        if let Some(other) = similar.first() {
            return Ok(MemoryWrite::CrossScopeDuplicate {
                scope: MemoryScope::parse(&other.scope).unwrap_or(MemoryScope::LongTerm),
                id: other.id.clone(),
            });
        }
        // 最近被用户拒绝过的同一句：TTL 内不再重新抽成候选，避免反复打扰审阅
        if self.rejected_ttl_days > 0 {
            let ttl_ms = self.rejected_ttl_days as u64 * 86_400_000;
            let min_updated_ms = wc_core::clock::now_ms().saturating_sub(ttl_ms);
            if let Some(row) = self
                .store
                .find_rejected_similar_memory(&normalized, min_updated_ms)
                .await
                .map_err(|error| error.to_string())?
            {
                return Ok(MemoryWrite::Duplicate { id: row.id });
            }
        }
        let layer = match entry.scope {
            MemoryScope::Session => "l1",
            MemoryScope::Daily => "l2",
            MemoryScope::LongTerm => "l3",
        };
        let row = self
            .store
            .insert_memory(new_memory_from_entry(&entry, layer))
            .await
            .map_err(|error| error.to_string())?;
        Ok(MemoryWrite::Created { id: row.id })
    }

    async fn upsert_summary(&self, entry: MemoryEntry) -> Result<(), String> {
        let source_json = json!({ "kind": "extract" }).to_string();
        match entry.scope {
            MemoryScope::Session => self
                .store
                .upsert_session_summary(
                    entry.session_id.as_deref().unwrap_or(""),
                    entry.day.as_deref().unwrap_or(""),
                    &entry.text,
                    Some(&source_json),
                )
                .await
                .map(|_| ())
                .map_err(|error| error.to_string()),
            MemoryScope::Daily => self
                .store
                .upsert_daily_summary(
                    entry.day.as_deref().unwrap_or(""),
                    &entry.text,
                    Some(&source_json),
                )
                .await
                .map(|_| ())
                .map_err(|error| error.to_string()),
            MemoryScope::LongTerm => Err("长期条目不能写成摘要".to_string()),
        }
    }

    async fn update_entry(
        &self,
        id: &str,
        text: &str,
        kind: Option<MemoryKind>,
    ) -> Result<bool, String> {
        let Some(row) = self
            .store
            .get_memory(id)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Ok(false);
        };
        if row.status == "rejected" {
            return Ok(false);
        }
        let text = text.trim();
        if text.is_empty() {
            return Ok(false);
        }
        let kind_text = kind
            .map(|kind| kind.as_str().to_string())
            .unwrap_or_else(|| row.kind.clone());
        // 编辑长期条目 → 转回草稿（候选），需要重新 accept。
        let status = if row.scope == "long_term" {
            "candidate"
        } else {
            row.status.as_str()
        };
        self.store
            .update_memory_content(
                id,
                text,
                &kind_text,
                row.entity.as_deref(),
                row.aliases_json.as_deref(),
                row.relation_json.as_deref(),
                status,
            )
            .await
            .map_err(|error| error.to_string())
    }

    async fn delete_entry(&self, id: &str) -> Result<bool, String> {
        // 0.1.1：模型提出的 delete 不硬删。已接受的长期条目转 rejected 待人工确认；
        // 其余（候选/摘要）才硬删。避免模型一次误判永久丢失事实。
        let Some(row) = self
            .store
            .get_memory(id)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Ok(false);
        };
        if row.scope == "long_term" && row.status == "accepted" {
            return self
                .store
                .set_memory_status(id, "rejected")
                .await
                .map_err(|error| error.to_string());
        }
        self.store
            .delete_memory(id)
            .await
            .map_err(|error| error.to_string())
    }

    async fn record_skip(
        &self,
        session_id: &str,
        run_id: Option<&str>,
        what: &str,
        reason: &str,
    ) -> Result<(), String> {
        self.store
            .insert_memory_skip(session_id, run_id, what, reason)
            .await
            .map_err(|error| error.to_string())
    }

    async fn record_recall(&self, record: RecallRecord) -> Result<(), String> {
        let injected_ids_json =
            serde_json::to_string(&record.injected_ids).unwrap_or_else(|_| "[]".to_string());
        let id = wc_core::ids::new_id("rc");
        self.store
            .insert_memory_recall(
                &id,
                &record.session_id,
                record.run_id.as_deref(),
                &record.query,
                &injected_ids_json,
                record.candidates_count,
                record.injected_count,
                record.block_tokens,
            )
            .await
            .map_err(|error| error.to_string())
    }
}

// ---------------------------------------------------------------- 人工操作（带不变式校验）

/// `POST /api/memory` 的输入。
#[derive(Debug, Clone, Deserialize)]
pub struct RememberInput {
    pub text: String,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub day: Option<String>,
    #[serde(default)]
    pub entity: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub relation: Option<Relation>,
}

/// `PATCH /api/memory/{id}` 的输入。
///
/// `entity` / `aliases` / `relation` 用三重语义：缺省 = 保持原值；`null` = 清空；有值 = 覆盖。
#[derive(Debug, Clone, Deserialize)]
pub struct EditInput {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default, deserialize_with = "optional_nullable")]
    pub entity: Option<Option<String>>,
    #[serde(default, deserialize_with = "optional_nullable")]
    pub aliases: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "optional_nullable")]
    pub relation: Option<Option<Relation>>,
}

/// 区分「字段缺省（`None`）」与「显式 null（`Some(None)`）」的 serde 助手。
fn optional_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.is_null() {
        Ok(Some(None))
    } else {
        serde_json::from_value::<T>(value)
            .map(|value| Some(Some(value)))
            .map_err(serde::de::Error::custom)
    }
}

/// `POST /api/memory/relate` 的输入。
#[derive(Debug, Clone, Deserialize)]
pub struct RelateInput {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
}

fn invalid(field: &str, message: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::Validation, message).with_field(field)
}

fn not_found(id: &str) -> ApiError {
    ApiError::new(ErrorCode::NotFound, format!("记忆不存在: {id}"))
}

fn scope_of(entry: &MemoryEntry) -> MemoryScope {
    entry.scope
}

/// 一条事实只住一个库：检查同句是否已在别的库 / 同库。
fn conflict_message(existing: &MemoryRow, same_scope: bool) -> ApiError {
    if same_scope {
        ApiError::new(
            ErrorCode::Conflict,
            format!(
                "同库（{}）已有同一句（id={}），无需重复添加",
                existing.scope, existing.id
            ),
        )
    } else {
        ApiError::new(
            ErrorCode::Conflict,
            format!(
                "另一库（{}）已有同一句（id={}）；请用 move 换库",
                existing.scope, existing.id
            ),
        )
    }
}

async fn ensure_single_home(
    store: &SqliteStore,
    text: &str,
    target_scope: MemoryScope,
    exclude_id: Option<&str>,
) -> Result<(), ApiError> {
    let normalized = normalize_memory_text(text);
    let similar = store
        .find_similar_memory(&normalized, exclude_id)
        .await
        .map_err(|error| error.to_api())?;
    if let Some(row) = similar
        .iter()
        .find(|row| row.scope == target_scope.as_str())
    {
        return Err(conflict_message(row, true));
    }
    if let Some(other) = similar.first() {
        return Err(conflict_message(other, false));
    }
    Ok(())
}

/// 写一条记忆（`/remember` 语义：人工写入直接 accepted）。
///
/// 只有长期条目走候选审阅；即使人工写入，也检查「一条事实只住一个库」。
pub async fn remember(store: &SqliteStore, input: RememberInput) -> Result<MemoryEntry, ApiError> {
    let text = input.text.trim().to_string();
    if text.is_empty() {
        return Err(invalid("text", "text 不能为空"));
    }
    let scope = match input.scope.as_deref() {
        Some(raw) => MemoryScope::parse(raw)
            .ok_or_else(|| invalid("scope", "scope 只能是 session / daily / long_term"))?,
        None => MemoryScope::LongTerm,
    };
    let kind = match input.kind.as_deref() {
        Some(raw) => MemoryKind::parse(raw),
        None => match scope {
            MemoryScope::Session => MemoryKind::SessionSummary,
            MemoryScope::Daily => MemoryKind::DailySummary,
            MemoryScope::LongTerm => MemoryKind::Fact,
        },
    };
    ensure_single_home(store, &text, scope, None).await?;

    let layer = match scope {
        MemoryScope::Session => "l1",
        MemoryScope::Daily => "l2",
        MemoryScope::LongTerm => "l3",
    };
    let is_summary = matches!(scope, MemoryScope::Session | MemoryScope::Daily);
    // 统一走 MemoryEntry::draft（不手抄字段）；摘要层 kind 对齐到目标层。
    let mut entry = MemoryEntry::draft(scope, kind, text, &SourceRef::user());
    entry.session_id = input.session_id.clone();
    // 摘要层同样补上日期（以前 daily 摘要会得到 day=NULL，合并/查询都对不上）。
    entry.day = Some(input.day.clone().unwrap_or_else(today));
    entry.kind = if is_summary {
        match scope {
            MemoryScope::Session => MemoryKind::SessionSummary,
            _ => MemoryKind::DailySummary,
        }
    } else {
        kind
    };
    entry.entity = (!is_summary).then(|| input.entity.clone()).flatten();
    entry.aliases = if is_summary {
        Vec::new()
    } else {
        input.aliases.clone()
    };
    entry.relation = (!is_summary).then(|| input.relation.clone()).flatten();
    entry.status = "accepted".to_string();
    let mut row_input = new_memory_from_entry(&entry, layer);
    row_input.source_json = Some(json!({ "kind": "user" }).to_string());
    // L2 每日摘要同一天只保留一行（唯一索引 + 按行合并），手工写入也走 upsert。
    let row = if scope == MemoryScope::Daily {
        store
            .upsert_daily_summary(
                entry.day.as_deref().unwrap_or(""),
                &entry.text,
                Some(&json!({ "kind": "user" }).to_string()),
            )
            .await
            .map_err(|error| error.to_api())?
    } else {
        store
            .insert_memory(row_input)
            .await
            .map_err(|error| error.to_api())?
    };
    Ok(entry_from_row(row))
}

/// 接受一条长期候选（`candidate` / `rejected` → `accepted`）。
pub async fn accept(store: &SqliteStore, id: &str) -> Result<MemoryEntry, ApiError> {
    let row = store
        .get_memory(id)
        .await
        .map_err(|error| error.to_api())?
        .ok_or_else(|| not_found(id))?;
    let entry = entry_from_row(row.clone());
    if scope_of(&entry) != MemoryScope::LongTerm {
        return Err(invalid("scope", "只有长期记忆（long_term）需要审阅"));
    }
    if row.status == "accepted" {
        return Ok(entry);
    }
    ensure_single_home(store, &entry.text, MemoryScope::LongTerm, Some(id)).await?;
    store
        .set_memory_status(id, "accepted")
        .await
        .map_err(|error| error.to_api())?;
    let row = store
        .get_memory(id)
        .await
        .map_err(|error| error.to_api())?
        .ok_or_else(|| not_found(id))?;
    Ok(entry_from_row(row))
}

/// 拒绝一条候选（`candidate` → `rejected`；不参与召回与去重）。
pub async fn reject(store: &SqliteStore, id: &str) -> Result<MemoryEntry, ApiError> {
    let row = store
        .get_memory(id)
        .await
        .map_err(|error| error.to_api())?
        .ok_or_else(|| not_found(id))?;
    store
        .set_memory_status(id, "rejected")
        .await
        .map_err(|error| error.to_api())?;
    let mut entry = entry_from_row(row);
    entry.status = "rejected".to_string();
    Ok(entry)
}

/// 编辑一条记忆：长期条目转回草稿（`candidate`），其余保持状态。
pub async fn edit(
    store: &SqliteStore,
    id: &str,
    input: EditInput,
) -> Result<MemoryEntry, ApiError> {
    let row = store
        .get_memory(id)
        .await
        .map_err(|error| error.to_api())?
        .ok_or_else(|| not_found(id))?;
    let existing = entry_from_row(row.clone());
    let text = match input.text.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(invalid("text", "text 不能为空"));
            }
            trimmed.to_string()
        }
        None => existing.text.clone(),
    };
    if input.text.is_some() {
        ensure_single_home(store, &text, existing.scope, Some(id)).await?;
    }
    let is_summary = matches!(existing.scope, MemoryScope::Session | MemoryScope::Daily);
    let kind = match input.kind.as_deref() {
        Some(raw) if !is_summary => MemoryKind::parse(raw),
        _ => existing.kind,
    };
    let entity = match &input.entity {
        None => existing.entity,
        Some(value) => value.clone(),
    };
    let aliases = match input.aliases {
        None => existing.aliases,
        Some(value) => value.unwrap_or_default(),
    };
    let relation = match &input.relation {
        None => existing.relation,
        Some(value) => value.clone(),
    };
    // 长期条目编辑后转回草稿（候选），需要重新 accept。
    let status = if existing.scope == MemoryScope::LongTerm {
        "candidate".to_string()
    } else {
        existing.status.clone()
    };
    let aliases_json =
        (!aliases.is_empty()).then(|| serde_json::to_string(&aliases).unwrap_or_default());
    let relation_json = relation
        .as_ref()
        .and_then(|relation| serde_json::to_string(relation).ok());
    store
        .update_memory_content(
            id,
            &text,
            kind.as_str(),
            entity.as_deref(),
            aliases_json.as_deref(),
            relation_json.as_deref(),
            &status,
        )
        .await
        .map_err(|error| error.to_api())?;
    let row = store
        .get_memory(id)
        .await
        .map_err(|error| error.to_api())?
        .ok_or_else(|| not_found(id))?;
    Ok(entry_from_row(row))
}

/// 换库（改 scope）。撞上目标库同一条 → 拒绝；移入长期库 → 转回草稿（候选）。
pub async fn move_entry(
    store: &SqliteStore,
    id: &str,
    target: MemoryScope,
    session_id: Option<&str>,
    day: Option<&str>,
) -> Result<MemoryEntry, ApiError> {
    let row = store
        .get_memory(id)
        .await
        .map_err(|error| error.to_api())?
        .ok_or_else(|| not_found(id))?;
    let existing = entry_from_row(row);
    if existing.scope != target {
        let normalized = normalize_memory_text(&existing.text);
        let similar = store
            .find_similar_memory(&normalized, Some(id))
            .await
            .map_err(|error| error.to_api())?;
        if let Some(target_hit) = similar.iter().find(|item| item.scope == target.as_str()) {
            return Err(ApiError::new(
                ErrorCode::Conflict,
                format!(
                    "目标库（{}）已有同一条（id={}）：请先决定删除哪一份",
                    target_hit.scope, target_hit.id
                ),
            ));
        }
        if let Some(other) = similar.first() {
            // 移动途中撞上第三库：同样拒绝并说清在哪
            return Err(conflict_message(other, false));
        }
    }
    let is_summary = matches!(target, MemoryScope::Session | MemoryScope::Daily);
    let status = if target == MemoryScope::LongTerm {
        "candidate"
    } else {
        "accepted"
    };
    let day_value = day
        .map(str::to_string)
        .or_else(|| existing.day.clone())
        .or_else(|| is_summary.then(today));
    let session_value = session_id
        .map(str::to_string)
        .or_else(|| existing.session_id.clone());
    store
        .move_memory(
            id,
            target.as_str(),
            session_value.as_deref(),
            day_value.as_deref(),
            status,
        )
        .await
        .map_err(|error| error.to_api())?;
    // 摘要类条目搬运后把 kind 对齐到目标层
    if is_summary {
        let kind = match target {
            MemoryScope::Session => MemoryKind::SessionSummary,
            _ => MemoryKind::DailySummary,
        };
        let row = store
            .get_memory(id)
            .await
            .map_err(|error| error.to_api())?
            .ok_or_else(|| not_found(id))?;
        let _ = store
            .update_memory_content(id, &row.text, kind.as_str(), None, None, None, status)
            .await
            .map_err(|error| error.to_api())?;
    }
    let row = store
        .get_memory(id)
        .await
        .map_err(|error| error.to_api())?
        .ok_or_else(|| not_found(id))?;
    Ok(entry_from_row(row))
}

/// 写一条实体关系（`subject --predicate--> object`，直接 accepted）。
pub async fn relate(store: &SqliteStore, input: RelateInput) -> Result<MemoryEntry, ApiError> {
    let subject = input.subject.trim().to_string();
    let predicate = input.predicate.trim().to_string();
    let object = input.object.trim().to_string();
    if subject.is_empty() {
        return Err(invalid("subject", "subject 不能为空"));
    }
    if predicate.is_empty() {
        return Err(invalid("predicate", "predicate 不能为空"));
    }
    if object.is_empty() {
        return Err(invalid("object", "object 不能为空"));
    }
    let text = input
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{subject} {predicate} {object}"));
    ensure_single_home(store, &text, MemoryScope::LongTerm, None).await?;
    // 统一走 MemoryEntry::draft（历史上手抄字段曾导致 relation 退化成普通 fact）。
    let mut entry = MemoryEntry::draft(
        MemoryScope::LongTerm,
        MemoryKind::Relation,
        text,
        &SourceRef::user(),
    );
    entry.session_id = None;
    entry.day = Some(today());
    entry.entity = Some(subject);
    entry.aliases = input.aliases;
    entry.relation = Some(Relation::new(predicate, object));
    entry.status = "accepted".to_string();
    let mut row_input = new_memory_from_entry(&entry, "l3");
    row_input.source_json = Some(json!({ "kind": "user" }).to_string());
    let row = store
        .insert_memory(row_input)
        .await
        .map_err(|error| error.to_api())?;
    Ok(entry_from_row(row))
}

/// 实体关系图：节点（实体 + 别名）与边（已接受的 relation 条目）。
pub async fn graph(store: &SqliteStore) -> Result<Value, ApiError> {
    let rows = store
        .list_memory(MemoryFilter {
            scope: Some("long_term".into()),
            status: Some("accepted".into()),
            limit: 500,
            ..Default::default()
        })
        .await
        .map_err(|error| error.to_api())?;
    let entries: Vec<MemoryEntry> = rows.into_iter().map(entry_from_row).collect();
    let mut nodes: Vec<Value> = Vec::new();
    let mut edges: Vec<Value> = Vec::new();
    let mut seen_entities: Vec<String> = Vec::new();
    for entry in &entries {
        if let Some(entity) = &entry.entity
            && !seen_entities.iter().any(|item| item == entity)
        {
            seen_entities.push(entity.clone());
            nodes.push(json!({
                "name": entity,
                "aliases": entries
                    .iter()
                    .filter(|other| other.entity.as_deref() == Some(entity.as_str()))
                    .flat_map(|other| other.aliases.clone())
                    .collect::<Vec<_>>(),
                "mentions": entries
                    .iter()
                    .filter(|other| {
                        other.entity.as_deref() == Some(entity.as_str())
                            || other
                                .relation
                                .as_ref()
                                .is_some_and(|relation| relation.object == *entity)
                    })
                    .count(),
            }));
        }
        if let Some(relation) = &entry.relation {
            let subject = entry.entity.clone().unwrap_or_default();
            if !subject.is_empty() && !seen_entities.iter().any(|item| item == &relation.object) {
                seen_entities.push(relation.object.clone());
                nodes.push(json!({
                    "name": relation.object,
                    "aliases": [],
                    "mentions": 1,
                }));
            }
            edges.push(json!({
                "id": entry.id,
                "subject": subject,
                "predicate": relation.predicate,
                "object": relation.object,
                "text": entry.text,
            }));
        }
    }
    Ok(json!({ "nodes": nodes, "edges": edges }))
}

/// 列表查询（服务层直接把业务条目给 API）。
pub async fn list(store: &SqliteStore, filter: MemoryFilter) -> Result<Vec<MemoryEntry>, ApiError> {
    let rows = store
        .list_memory(filter)
        .await
        .map_err(|error| error.to_api())?;
    Ok(rows.into_iter().map(entry_from_row).collect())
}

/// `POST /api/memory/bulk`：批量接受/拒绝/删除（逐条结果，不整体失败）。
pub async fn bulk(store: &SqliteStore, ids: Vec<String>, action: &str) -> Result<Value, ApiError> {
    if ids.is_empty() {
        return Err(invalid("ids", "ids 不能为空"));
    }
    if ids.len() > 200 {
        return Err(invalid("ids", "一次最多处理 200 条"));
    }
    if !matches!(action, "accept" | "reject" | "delete") {
        return Err(invalid("action", "action 只能是 accept / reject / delete"));
    }
    let mut results = Vec::new();
    let mut applied = 0usize;
    for id in &ids {
        let outcome: Result<(), ApiError> = match action {
            "accept" => accept(store, id).await.map(|_| ()),
            "reject" => reject(store, id).await.map(|_| ()),
            _ => match store.delete_memory(id).await {
                Ok(true) => Ok(()),
                Ok(false) => Err(not_found(id)),
                Err(error) => Err(error.to_api()),
            },
        };
        match outcome {
            Ok(()) => {
                applied += 1;
                results.push(json!({ "id": id, "ok": true }));
            }
            Err(error) => {
                results.push(json!({ "id": id, "ok": false, "error": error.message }));
            }
        }
    }
    Ok(json!({
        "action": action,
        "applied": applied,
        "failed": results.len() - applied,
        "results": results,
    }))
}

/// 把超过 TTL 未审阅的长期候选归档为 rejected（`memory.candidate_ttl_days`，0 = 关闭）。
pub async fn expire_candidates(store: &SqliteStore, ttl_days: i64) -> Result<usize, ApiError> {
    if ttl_days <= 0 {
        return Ok(0);
    }
    let today = today();
    let Some(cutoff_day) = days_ago(&today, ttl_days) else {
        return Ok(0);
    };
    let cutoff = format!("{cutoff_day}T00:00:00.000Z");
    let now = wc_core::clock::now_rfc3339();
    store
        .expire_candidate_memories(&cutoff, &now)
        .await
        .map_err(|error| error.to_api())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_ago_handles_month_and_year_boundaries() {
        assert_eq!(days_ago("2026-12-21", 2).as_deref(), Some("2026-12-19"));
        assert_eq!(days_ago("2026-01-01", 1).as_deref(), Some("2025-12-31"));
        assert_eq!(days_ago("2024-03-01", 1).as_deref(), Some("2024-02-29"));
        assert_eq!(days_ago("not-a-date", 2), None);
    }

    #[tokio::test]
    async fn record_skip_persists_audit_row() {
        let (store, _dir) = memory_store().await;
        store
            .insert_memory_skip("s_skip", Some("r_1"), "一次性的执行细节", "不可复用")
            .await
            .unwrap();
        let count: i64 = store
            .db()
            .run(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM memory_skips WHERE session_id = 's_skip'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    async fn memory_store() -> (Arc<SqliteStore>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = wc_store::Db::open(&dir.path().join("memory.db")).unwrap();
        db.run_sync(wc_store::migrations::apply).unwrap();
        (Arc::new(SqliteStore::new(db)), dir)
    }

    fn remember_input(text: &str, scope: Option<&str>) -> RememberInput {
        RememberInput {
            text: text.to_string(),
            scope: scope.map(str::to_string),
            kind: None,
            session_id: None,
            day: None,
            entity: None,
            aliases: Vec::new(),
            relation: None,
        }
    }

    #[tokio::test]
    async fn remember_rejects_same_fact_in_another_scope_and_hints_move() {
        let (store, _dir) = memory_store().await;
        let first = remember(store.as_ref(), remember_input("统一用 pnpm 安装依赖", None))
            .await
            .unwrap();
        assert_eq!(first.scope, MemoryScope::LongTerm);
        assert_eq!(first.status, "accepted");
        assert_eq!(first.kind, MemoryKind::Fact);

        // 同库重复 → 409（同库提示）
        let same = remember(
            store.as_ref(),
            remember_input("统一用 pnpm   安装依赖", None),
        )
        .await
        .unwrap_err();
        assert_eq!(same.code, ErrorCode::Conflict);
        assert!(same.message.contains("同库"), "{}", same.message);

        // 另一库重复 → 409 并提示 move
        let other = remember(
            store.as_ref(),
            remember_input("统一用 pnpm 安装依赖", Some("daily")),
        )
        .await
        .unwrap_err();
        assert_eq!(other.code, ErrorCode::Conflict);
        assert!(other.message.contains("move"), "{}", other.message);
        assert!(other.message.contains("long_term"), "{}", other.message);

        // 大小写/空白差异也算同一句
        let caseless = remember(
            store.as_ref(),
            remember_input(" 统一用 PNPM 安装依赖 ", None),
        )
        .await
        .unwrap_err();
        assert_eq!(caseless.code, ErrorCode::Conflict);
    }

    #[tokio::test]
    async fn accept_makes_candidate_recallable_and_reject_removes_it() {
        let (store, _dir) = memory_store().await;
        let adapter = SqliteMemoryStore::new(store.clone());
        let entry = MemoryEntry::draft(
            MemoryScope::LongTerm,
            MemoryKind::Convention,
            "提交前先跑 cargo fmt",
            &wc_agent::SourceRef::user(),
        );
        let MemoryWrite::Created { id } = adapter.add_candidate(entry).await.unwrap() else {
            panic!("应新建候选");
        };
        // 候选不参与召回
        assert!(adapter.recall("s_1", &today()).await.unwrap().is_empty());

        // 接受 → 可召回
        let accepted = accept(store.as_ref(), &id).await.unwrap();
        assert_eq!(accepted.status, "accepted");
        let recalled = adapter.recall("s_1", &today()).await.unwrap();
        assert_eq!(recalled.len(), 1);
        assert_eq!(recalled[0].text, "提交前先跑 cargo fmt");

        // 拒绝 → 不召回
        let rejected = reject(store.as_ref(), &id).await.unwrap();
        assert_eq!(rejected.status, "rejected");
        assert!(adapter.recall("s_1", &today()).await.unwrap().is_empty());

        // 非长期条目不能被 accept
        let summary = remember(
            store.as_ref(),
            remember_input("会话摘要一句", Some("session")),
        )
        .await
        .unwrap();
        let error = accept(store.as_ref(), &summary.id).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::Validation);
    }

    #[tokio::test]
    async fn edit_turns_long_term_back_to_candidate_and_rechecks_duplicates() {
        let (store, _dir) = memory_store().await;
        let entry = remember(store.as_ref(), remember_input("旧的事实正文", None))
            .await
            .unwrap();
        assert_eq!(entry.status, "accepted");

        // 编辑（不改正文，只加实体）→ 转回候选
        let edited = edit(
            store.as_ref(),
            &entry.id,
            EditInput {
                text: None,
                kind: Some("convention".into()),
                entity: Some(Some("gateway".into())),
                aliases: Some(Some(vec!["gw".into()])),
                relation: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(edited.status, "candidate", "长期条目编辑后要重新审阅");
        assert_eq!(edited.kind, MemoryKind::Convention);
        assert_eq!(edited.entity.as_deref(), Some("gateway"));
        assert_eq!(edited.aliases, vec!["gw".to_string()]);

        // 编辑撞上另一库同句 → 409
        let daily = remember(store.as_ref(), remember_input("每日一句", Some("daily")))
            .await
            .unwrap();
        let conflict = edit(
            store.as_ref(),
            &daily.id,
            EditInput {
                text: Some("旧的事实正文".into()),
                kind: None,
                entity: None,
                aliases: None,
                relation: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(conflict.code, ErrorCode::Conflict);
        assert!(conflict.message.contains("move"), "{}", conflict.message);
    }

    #[tokio::test]
    async fn move_into_long_term_becomes_candidate_and_target_collision_is_rejected() {
        let (store, _dir) = memory_store().await;
        let daily = remember(
            store.as_ref(),
            remember_input("每天要写一句总结", Some("daily")),
        )
        .await
        .unwrap();
        let moved = move_entry(store.as_ref(), &daily.id, MemoryScope::LongTerm, None, None)
            .await
            .unwrap();
        assert_eq!(moved.scope, MemoryScope::LongTerm);
        assert_eq!(moved.status, "candidate", "移入长期库要重新审阅");

        // 目标库已有同一条：直接插两条同句到不同库，再 move 撞上
        let row_daily = store
            .insert_memory(wc_store::NewMemory {
                id: "mem_collide_daily".into(),
                scope: "daily".into(),
                session_id: None,
                day: Some("2026-12-20".into()),
                layer: Some("l2".into()),
                kind: "fact".into(),
                text: "同一句事实".into(),
                entity: None,
                aliases_json: None,
                relation_json: None,
                status: "accepted".into(),
                source_json: None,
                asset_ids_json: "[]".into(),
                evidence_ids_json: "[]".into(),
                scope_key: String::new(),
                valid_until: None,
            })
            .await
            .unwrap();
        assert_eq!(row_daily.scope, "daily");
        let row_session = store
            .insert_memory(wc_store::NewMemory {
                id: "mem_collide_session".into(),
                scope: "session".into(),
                session_id: Some("s_1".into()),
                day: Some("2026-12-20".into()),
                layer: Some("l1".into()),
                kind: "fact".into(),
                text: "同一句事实".into(),
                entity: None,
                aliases_json: None,
                relation_json: None,
                status: "accepted".into(),
                source_json: None,
                asset_ids_json: "[]".into(),
                evidence_ids_json: "[]".into(),
                scope_key: String::new(),
                valid_until: None,
            })
            .await
            .unwrap();
        assert_eq!(row_session.scope, "session");
        let collision = move_entry(
            store.as_ref(),
            &row_session.id,
            MemoryScope::Daily,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(collision.code, ErrorCode::Conflict);
        assert!(
            collision.message.contains("目标库"),
            "{}",
            collision.message
        );
        assert!(
            collision.message.contains("mem_collide_daily"),
            "{}",
            collision.message
        );
    }

    #[tokio::test]
    async fn relate_builds_graph_and_dedupes() {
        let (store, _dir) = memory_store().await;
        let edge = relate(
            store.as_ref(),
            RelateInput {
                subject: "api".into(),
                predicate: "depends-on".into(),
                object: "db".into(),
                text: None,
                aliases: vec!["API".into()],
            },
        )
        .await
        .unwrap();
        assert_eq!(edge.kind, MemoryKind::Relation);
        assert_eq!(edge.status, "accepted");
        assert_eq!(edge.entity.as_deref(), Some("api"));
        assert_eq!(edge.text, "api depends-on db");

        let duplicate = relate(
            store.as_ref(),
            RelateInput {
                subject: "api".into(),
                predicate: "depends-on".into(),
                object: "db".into(),
                text: None,
                aliases: vec![],
            },
        )
        .await
        .unwrap_err();
        assert_eq!(duplicate.code, ErrorCode::Conflict);

        let graph = graph(store.as_ref()).await.unwrap();
        assert_eq!(graph["edges"].as_array().unwrap().len(), 1);
        assert_eq!(graph["edges"][0]["subject"], "api");
        assert_eq!(graph["edges"][0]["predicate"], "depends-on");
        let nodes = graph["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 2, "subject 与 object 都是节点: {nodes:?}");
        assert!(
            nodes
                .iter()
                .any(|node| node["name"] == "api" && node["aliases"][0] == "API")
        );
        assert!(nodes.iter().any(|node| node["name"] == "db"));
    }

    #[tokio::test]
    async fn summaries_merge_idempotently_and_are_recalled_for_their_session() {
        let (store, _dir) = memory_store().await;
        let adapter = SqliteMemoryStore::new(store.clone());
        let mut l1 = MemoryEntry::draft(
            MemoryScope::Session,
            MemoryKind::SessionSummary,
            "目标：修 bug",
            &wc_agent::SourceRef::user(),
        );
        l1.session_id = Some("s_1".into());
        adapter.upsert_summary(l1.clone()).await.unwrap();
        adapter.upsert_summary(l1).await.unwrap();
        let sessions = list(
            store.as_ref(),
            MemoryFilter {
                scope: Some("session".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(sessions.len(), 1, "同会话摘要只留一行");

        let mut l2 = MemoryEntry::draft(
            MemoryScope::Daily,
            MemoryKind::DailySummary,
            "要点：A\n决定：B",
            &wc_agent::SourceRef::user(),
        );
        l2.day = Some("2026-12-20".into());
        adapter.upsert_summary(l2.clone()).await.unwrap();
        let mut again = l2.clone();
        again.text = "决定：B\n待续：C".into();
        adapter.upsert_summary(again).await.unwrap();
        let dailies = list(
            store.as_ref(),
            MemoryFilter {
                scope: Some("daily".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(dailies.len(), 1);
        assert_eq!(dailies[0].text, "要点：A\n决定：B\n待续：C");

        // 召回：s_1 的 L1 + L2；别的会话没有 L1
        let recalled = adapter.recall("s_1", "2026-12-20").await.unwrap();
        assert_eq!(recalled.len(), 2);
        let other = adapter.recall("s_other", "2026-12-20").await.unwrap();
        assert_eq!(other.len(), 1, "别的会话只看到日摘要");
        assert_eq!(other[0].scope, MemoryScope::Daily);
    }
}
