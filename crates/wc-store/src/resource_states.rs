//! 提示资源启停状态（`resource_states`）：内置技能与手动技能统一在此记录 enabled。

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::store_channel::SqliteStore;
use crate::Result;

/// 一条资源启停记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceState {
    pub scope: String,
    pub kind: String,
    pub name: String,
    pub enabled: bool,
    pub updated_at: String,
}

impl SqliteStore {
    pub async fn list_resource_states(&self) -> Result<Vec<ResourceState>> {
        self.db()
            .run(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT scope, kind, name, enabled, updated_at FROM resource_states",
                )?;
                let rows = stmt.query_map([], |row| {
                    Ok(ResourceState {
                        scope: row.get(0)?,
                        kind: row.get(1)?,
                        name: row.get(2)?,
                        enabled: row.get::<_, i64>(3)? != 0,
                        updated_at: row.get(4)?,
                    })
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(Into::into)
            })
            .await
    }

    pub async fn set_resource_state(
        &self,
        scope: &str,
        kind: &str,
        name: &str,
        enabled: bool,
    ) -> Result<()> {
        let scope = scope.to_string();
        let kind = kind.to_string();
        let name = name.to_string();
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO resource_states(scope, kind, name, enabled, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(scope, kind, name) DO UPDATE SET
                        enabled = excluded.enabled, updated_at = excluded.updated_at",
                    params![scope, kind, name, i64::from(enabled), now],
                )?;
                Ok(())
            })
            .await
    }

    pub async fn clear_resource_state(&self, scope: &str, kind: &str, name: &str) -> Result<()> {
        let scope = scope.to_string();
        let kind = kind.to_string();
        let name = name.to_string();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "DELETE FROM resource_states WHERE scope = ?1 AND kind = ?2 AND name = ?3",
                    params![scope, kind, name],
                )?;
                Ok(())
            })
            .await
    }
}
