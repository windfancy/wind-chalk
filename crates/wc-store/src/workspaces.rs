//! 工作空间绑定（`workspaces`）：工作台与实体文件夹的映射（0.3.4）。

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::store_channel::SqliteStore;
use crate::{Result, StoreError};

/// 一条已绑定的工作空间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRow {
    pub id: i64,
    pub name: String,
    pub root_path: String,
    pub description: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// 新建工作空间输入。
#[derive(Debug, Clone)]
pub struct NewWorkspace {
    pub name: String,
    pub root_path: String,
    pub description: Option<String>,
}

const COLUMNS: &str = "id, name, root_path, description, created_at, updated_at";

fn row_to_workspace(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkspaceRow> {
    Ok(WorkspaceRow {
        id: row.get(0)?,
        name: row.get(1)?,
        root_path: row.get(2)?,
        description: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

impl SqliteStore {
    pub async fn list_workspaces(&self) -> Result<Vec<WorkspaceRow>> {
        self.db()
            .run(|conn| {
                let sql = format!("SELECT {COLUMNS} FROM workspaces ORDER BY name COLLATE NOCASE");
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map([], row_to_workspace)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(StoreError::from)
            })
            .await
    }

    pub async fn get_workspace(&self, id: i64) -> Result<Option<WorkspaceRow>> {
        self.db()
            .run(move |conn| {
                let sql = format!("SELECT {COLUMNS} FROM workspaces WHERE id = ?1");
                conn.query_row(&sql, params![id], row_to_workspace)
                    .optional()
                    .map_err(StoreError::from)
            })
            .await
    }

    pub async fn get_workspace_by_path(&self, root_path: &str) -> Result<Option<WorkspaceRow>> {
        let root_path = root_path.to_string();
        self.db()
            .run(move |conn| {
                let sql = format!("SELECT {COLUMNS} FROM workspaces WHERE root_path = ?1");
                conn.query_row(&sql, params![root_path], row_to_workspace)
                    .optional()
                    .map_err(StoreError::from)
            })
            .await
    }

    pub async fn create_workspace(&self, input: NewWorkspace) -> Result<WorkspaceRow> {
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO workspaces(name, root_path, description, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?4)",
                    params![
                        input.name.trim(),
                        input.root_path.trim(),
                        input.description,
                        now
                    ],
                )?;
                let id = conn.last_insert_rowid();
                let sql = format!("SELECT {COLUMNS} FROM workspaces WHERE id = ?1");
                conn.query_row(&sql, params![id], row_to_workspace)
                    .map_err(StoreError::from)
            })
            .await
    }

    pub async fn update_workspace(
        &self,
        id: i64,
        name: &str,
        description: Option<&str>,
    ) -> Result<Option<WorkspaceRow>> {
        let name = name.trim().to_string();
        let description = description.map(str::to_string);
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let changed = conn.execute(
                    "UPDATE workspaces SET name = ?2, description = ?3, updated_at = ?4 WHERE id = ?1",
                    params![id, name, description, now],
                )?;
                if changed == 0 {
                    return Ok(None);
                }
                let sql = format!("SELECT {COLUMNS} FROM workspaces WHERE id = ?1");
                conn.query_row(&sql, params![id], row_to_workspace)
                    .optional()
                    .map_err(StoreError::from)
            })
            .await
    }

    /// 解绑工作空间（外键 ON DELETE SET NULL 会清掉会话的 workspace_id；不删实体目录）。
    pub async fn delete_workspace(&self, id: i64) -> Result<bool> {
        self.db()
            .run(move |conn| {
                let changed = conn.execute("DELETE FROM workspaces WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }
}
