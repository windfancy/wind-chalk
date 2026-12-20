//! 通知渠道与投递记录（`notify_channels` / `notify_deliveries`）。

use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};

use crate::{Result, SqliteStore};

/// 通知渠道。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NotifyChannelRow {
    pub id: String,
    pub name: String,
    /// `webhook` / `feishu` / `dingtalk`
    pub kind: String,
    pub url: String,
    #[serde(skip_serializing)]
    pub secret: Option<String>,
    /// JSON 数组：订阅事件；空数组 = 全部事件
    pub events: String,
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// 新建通知渠道。
#[derive(Debug, Clone)]
pub struct NewNotifyChannel {
    pub name: String,
    pub kind: String,
    pub url: String,
    pub secret: Option<String>,
    pub events: String,
    pub enabled: bool,
}

/// 更新通知渠道（`None` = 不改）。
#[derive(Debug, Clone, Default)]
pub struct NotifyChannelPatch {
    pub name: Option<String>,
    pub kind: Option<String>,
    pub url: Option<String>,
    pub secret: Option<String>,
    pub events: Option<String>,
    pub enabled: Option<bool>,
}

/// 一次投递记录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NotifyDeliveryRow {
    pub id: String,
    pub channel_id: Option<String>,
    pub channel_name: Option<String>,
    pub event: String,
    pub ok: bool,
    pub status_code: Option<i64>,
    pub error: Option<String>,
    pub created_at: String,
}

const COLUMNS: &str = "id, name, kind, url, secret, events, enabled, created_at, updated_at";

fn row_to_channel(row: &Row<'_>) -> rusqlite::Result<NotifyChannelRow> {
    Ok(NotifyChannelRow {
        id: row.get(0)?,
        name: row.get(1)?,
        kind: row.get(2)?,
        url: row.get(3)?,
        secret: row.get(4)?,
        events: row.get(5)?,
        enabled: row.get::<_, i64>(6)? != 0,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn row_to_delivery(row: &Row<'_>) -> rusqlite::Result<NotifyDeliveryRow> {
    Ok(NotifyDeliveryRow {
        id: row.get(0)?,
        channel_id: row.get(1)?,
        channel_name: row.get(2)?,
        event: row.get(3)?,
        ok: row.get::<_, i64>(4)? != 0,
        status_code: row.get(5)?,
        error: row.get(6)?,
        created_at: row.get(7)?,
    })
}

impl SqliteStore {
    pub async fn list_notify_channels(&self) -> Result<Vec<NotifyChannelRow>> {
        self.db()
            .run(|conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {COLUMNS} FROM notify_channels ORDER BY created_at ASC, rowid ASC"
                ))?;
                let rows = stmt
                    .query_map([], row_to_channel)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
    }

    pub async fn get_notify_channel(&self, id: &str) -> Result<Option<NotifyChannelRow>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {COLUMNS} FROM notify_channels WHERE id = ?1"
                ))?;
                let mut rows = stmt.query_map(params![id], row_to_channel)?;
                Ok(rows.next().transpose()?)
            })
            .await
    }

    pub async fn create_notify_channel(&self, input: NewNotifyChannel) -> Result<NotifyChannelRow> {
        let id = wc_core::ids::new_id("ntf");
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO notify_channels (id, name, kind, url, secret, events, enabled, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
                    params![
                        id,
                        input.name,
                        input.kind,
                        input.url,
                        input.secret,
                        input.events,
                        i64::from(input.enabled),
                        now,
                    ],
                )?;
                let row = conn.query_row(
                    &format!("SELECT {COLUMNS} FROM notify_channels WHERE id = ?1"),
                    params![id],
                    row_to_channel,
                )?;
                Ok(row)
            })
            .await
    }

    pub async fn update_notify_channel(
        &self,
        id: &str,
        patch: NotifyChannelPatch,
    ) -> Result<Option<NotifyChannelRow>> {
        let id = id.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {COLUMNS} FROM notify_channels WHERE id = ?1"
                ))?;
                let mut rows = stmt.query_map(params![id], row_to_channel)?;
                let Some(mut row) = rows.next().transpose()? else {
                    return Ok(None);
                };
                if let Some(name) = patch.name {
                    row.name = name;
                }
                if let Some(kind) = patch.kind {
                    row.kind = kind;
                }
                if let Some(url) = patch.url {
                    row.url = url;
                }
                if let Some(secret) = patch.secret {
                    row.secret = if secret.trim().is_empty() {
                        None
                    } else {
                        Some(secret)
                    };
                }
                if let Some(events) = patch.events {
                    row.events = events;
                }
                if let Some(enabled) = patch.enabled {
                    row.enabled = enabled;
                }
                row.updated_at = now;
                conn.execute(
                    "UPDATE notify_channels SET name = ?2, kind = ?3, url = ?4, secret = ?5, events = ?6, enabled = ?7, updated_at = ?8 WHERE id = ?1",
                    params![
                        row.id,
                        row.name,
                        row.kind,
                        row.url,
                        row.secret,
                        row.events,
                        i64::from(row.enabled),
                        row.updated_at,
                    ],
                )?;
                Ok(Some(row))
            })
            .await
    }

    pub async fn delete_notify_channel(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let changed =
                    conn.execute("DELETE FROM notify_channels WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    pub async fn insert_notify_delivery(
        &self,
        channel_id: Option<String>,
        channel_name: Option<String>,
        event: String,
        ok: bool,
        status_code: Option<i64>,
        error: Option<String>,
    ) -> Result<()> {
        let id = wc_core::ids::new_id("nd");
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO notify_deliveries (id, channel_id, channel_name, event, ok, status_code, error, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![id, channel_id, channel_name, event, i64::from(ok), status_code, error, now],
                )?;
                Ok(())
            })
            .await
    }

    pub async fn list_notify_deliveries(&self, limit: usize) -> Result<Vec<NotifyDeliveryRow>> {
        let limit = limit.clamp(1, 200) as i64;
        self.db()
            .run(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, channel_id, channel_name, event, ok, status_code, error, created_at
                     FROM notify_deliveries ORDER BY created_at DESC, rowid DESC LIMIT ?1",
                )?;
                let rows = stmt
                    .query_map(params![limit], row_to_delivery)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
    }

    pub async fn prune_notify_deliveries(&self, keep: usize) -> Result<()> {
        let keep = keep.clamp(1, 10_000) as i64;
        self.db()
            .run(move |conn| {
                conn.execute(
                    "DELETE FROM notify_deliveries WHERE id NOT IN (
                        SELECT id FROM notify_deliveries ORDER BY created_at DESC, rowid DESC LIMIT ?1
                     )",
                    params![keep],
                )?;
                Ok(())
            })
            .await
    }
}
