//! 附件仓储（§5.7，`attachments` 表在 `0001_init.sql` 已有）。
//!
//! 字节存放在 `data/files/<sha256>`（与证据同去重逻辑但单独目录）；本模块只管元数据行。

use rusqlite::{OptionalExtension, params};

use crate::{Result, SqliteStore};

/// 一行附件元数据。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AttachmentRow {
    pub id: String,
    pub session_id: String,
    pub message_id: Option<i64>,
    pub sha256: String,
    pub bytes: i64,
    pub mime: String,
    pub name: String,
    pub created_at: String,
}

/// 新建附件元数据。
#[derive(Debug, Clone)]
pub struct NewAttachment {
    pub id: String,
    pub session_id: String,
    pub sha256: String,
    pub bytes: i64,
    pub mime: String,
    pub name: String,
}

impl SqliteStore {
    /// 插入附件元数据。
    pub async fn insert_attachment(&self, input: NewAttachment) -> Result<AttachmentRow> {
        let created_at = wc_core::clock::now_rfc3339();
        let row = AttachmentRow {
            id: input.id,
            session_id: input.session_id,
            message_id: None,
            sha256: input.sha256,
            bytes: input.bytes,
            mime: input.mime,
            name: input.name,
            created_at,
        };
        let cloned = row.clone();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO attachments(id, session_id, message_id, sha256, bytes, mime, name, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        cloned.id,
                        cloned.session_id,
                        cloned.message_id,
                        cloned.sha256,
                        cloned.bytes,
                        cloned.mime,
                        cloned.name,
                        cloned.created_at
                    ],
                )?;
                Ok(())
            })
            .await?;
        Ok(row)
    }

    /// 取一条附件。
    pub async fn get_attachment(&self, id: &str) -> Result<Option<AttachmentRow>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT id, session_id, message_id, sha256, bytes, mime, name, created_at
                         FROM attachments WHERE id = ?1",
                        params![id],
                        row_to_attachment,
                    )
                    .optional()?)
            })
            .await
    }

    /// 列某个会话的附件（新的在前）。
    pub async fn list_attachments(&self, session_id: &str) -> Result<Vec<AttachmentRow>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT id, session_id, message_id, sha256, bytes, mime, name, created_at
                     FROM attachments WHERE session_id = ?1 ORDER BY created_at DESC, id DESC",
                )?;
                let rows = statement.query_map(params![session_id], row_to_attachment)?;
                let mut list = Vec::new();
                for row in rows {
                    list.push(row?);
                }
                Ok(list)
            })
            .await
    }

    /// 把附件挂到某条消息上。
    pub async fn attach_attachment_to_message(&self, id: &str, message_id: i64) -> Result<bool> {
        let id = id.to_string();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE attachments SET message_id = ?2 WHERE id = ?1",
                    params![id, message_id],
                )?;
                Ok(changed > 0)
            })
            .await
    }
}

fn row_to_attachment(row: &rusqlite::Row<'_>) -> rusqlite::Result<AttachmentRow> {
    Ok(AttachmentRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        message_id: row.get(2)?,
        sha256: row.get(3)?,
        bytes: row.get(4)?,
        mime: row.get(5)?,
        name: row.get(6)?,
        created_at: row.get(7)?,
    })
}
