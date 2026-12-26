//! 证据账本（§6.2）：内容寻址落盘 + 去重 + 关联表（`evidence_links`）。
//!
//! 布局：`data/evidence/<sha256>`（临时文件 + rename 原子落盘）；同一
//! `(session_id, sha256, kind)` 复用同一条内容主表行；每次产出（运行/工具调用/节点）
//! 都插入一条 `evidence_links` 关联，查询按关联表检索。

use std::path::Path;
use std::time::{Duration, SystemTime};

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store_channel::SqliteStore;
use crate::{Result, StoreError};

/// 一条待写入的证据。
#[derive(Debug, Clone)]
pub struct NewEvidence {
    pub session_id: String,
    pub run_id: Option<String>,
    pub tool_call_id: Option<String>,
    pub node_key: Option<String>,
    /// `tool_output` / `artifact` / `test` / `file`。
    pub kind: String,
    pub bytes: Vec<u8>,
    pub mime: Option<String>,
    pub meta_json: Option<String>,
}

/// 证据行（主表属性 + 最近一条关联的上下文）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceRow {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub tool_call_id: Option<String>,
    pub kind: String,
    pub path: String,
    pub sha256: String,
    pub bytes: i64,
    pub mime: Option<String>,
    pub meta_json: Option<String>,
    pub created_at: String,
}

impl SqliteStore {
    /// 写入证据：算 hash → 落文件 → 写（或复用）主表行并追加一条关联。
    pub async fn write_evidence(&self, dir: &Path, input: NewEvidence) -> Result<EvidenceRow> {
        let sha256 = hex::encode(Sha256::digest(&input.bytes));
        let path = dir.join(&sha256);
        write_content_addressed(dir, &path, &input.bytes).await?;

        let new_id = wc_core::ids::new_id("ev");
        let link_id = wc_core::ids::new_id("el");
        let now = wc_core::clock::now_rfc3339();
        let relative = path.to_string_lossy().replace('\\', "/");
        let bytes = input.bytes.len() as i64;
        let sha_for_query = sha256.clone();

        let row = self
            .db()
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                let existing: Option<String> = transaction
                    .query_row(
                        "SELECT id FROM evidence WHERE session_id = ?1 AND sha256 = ?2 AND kind = ?3 LIMIT 1",
                        params![input.session_id, sha_for_query, input.kind],
                        |row| row.get(0),
                    )
                    .optional()?;
                let id = match existing {
                    Some(existing) => existing,
                    None => {
                        transaction.execute(
                            "INSERT INTO evidence(id, session_id, kind, sha256, path, bytes, mime, created_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                            params![
                                new_id,
                                input.session_id,
                                input.kind,
                                sha256,
                                relative,
                                bytes,
                                input.mime,
                                now,
                            ],
                        )?;
                        new_id
                    }
                };
                transaction.execute(
                    "INSERT OR IGNORE INTO evidence_links(id, evidence_id, session_id, run_id,
                                                          tool_call_id, node_key, meta_json, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        link_id,
                        id,
                        input.session_id,
                        input.run_id,
                        input.tool_call_id,
                        input.node_key,
                        input.meta_json,
                        now,
                    ],
                )?;
                transaction.commit()?;
                get_evidence_sync(conn, &id)?
                    .ok_or_else(|| StoreError::Migration("证据写入后读不回".into()))
            })
            .await?;
        Ok(row)
    }

    /// 按 id 取证据行。
    pub async fn get_evidence(&self, id: &str) -> Result<Option<EvidenceRow>> {
        let id = id.to_string();
        self.db()
            .run(move |conn| get_evidence_sync(conn, &id))
            .await
    }

    /// 某会话（含其全部后代子会话）通过关联表关联到的全部证据（新的在前）。
    pub async fn evidence_for_session(&self, session_id: &str) -> Result<Vec<EvidenceRow>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "WITH RECURSIVE tree(id) AS (
                         SELECT id FROM sessions WHERE id = ?1
                         UNION ALL
                         SELECT s.id FROM sessions s JOIN tree t ON s.parent_session_id = t.id
                     )
                     SELECT DISTINCT e.id, e.session_id, e.kind, e.path, e.sha256, e.bytes, e.mime,
                            e.created_at, e.path,
                            (SELECT l.run_id FROM evidence_links l WHERE l.evidence_id = e.id
                              ORDER BY l.created_at DESC, l.id DESC LIMIT 1),
                            (SELECT l.tool_call_id FROM evidence_links l WHERE l.evidence_id = e.id
                              ORDER BY l.created_at DESC, l.id DESC LIMIT 1),
                            (SELECT l.meta_json FROM evidence_links l WHERE l.evidence_id = e.id
                              ORDER BY l.created_at DESC, l.id DESC LIMIT 1)
                     FROM evidence e
                     JOIN evidence_links l ON l.evidence_id = e.id
                     WHERE l.session_id IN (SELECT id FROM tree)
                     ORDER BY e.created_at DESC, e.id DESC",
                )?;
                let rows = statement.query_map(params![session_id], row_to_evidence)?;
                let mut collected = Vec::new();
                for row in rows {
                    collected.push(row?);
                }
                Ok(collected)
            })
            .await
    }

    /// 某次运行的证据 id 列表（按关联表检索；同一证据跨运行重复产出也能查到）。
    pub async fn evidence_ids_for_run(&self, run_id: &str) -> Result<Vec<String>> {
        let run_id = run_id.to_string();
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT DISTINCT l.evidence_id FROM evidence_links l
                     JOIN evidence e ON e.id = l.evidence_id
                     WHERE l.run_id = ?1
                     ORDER BY e.created_at ASC, e.id ASC",
                )?;
                let rows = statement.query_map(params![run_id], |row| row.get::<_, String>(0))?;
                let mut ids = Vec::new();
                for row in rows {
                    ids.push(row?);
                }
                Ok(ids)
            })
            .await
    }

    /// 某次运行在指定节点上产出的证据 id 列表。
    pub async fn evidence_ids_for_run_node(
        &self,
        run_id: &str,
        node_key: &str,
    ) -> Result<Vec<String>> {
        let run_id = run_id.to_string();
        let node_key = node_key.to_string();
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT DISTINCT l.evidence_id FROM evidence_links l
                     JOIN evidence e ON e.id = l.evidence_id
                     WHERE l.run_id = ?1 AND l.node_key = ?2
                     ORDER BY e.created_at ASC, e.id ASC",
                )?;
                let rows =
                    statement.query_map(params![run_id, node_key], |row| row.get::<_, String>(0))?;
                let mut ids = Vec::new();
                for row in rows {
                    ids.push(row?);
                }
                Ok(ids)
            })
            .await
    }

    /// 证据 id 是否属于给定会话树（根会话 + 全部后代子会话）。
    pub async fn evidence_in_session_tree(
        &self,
        root_session_id: &str,
        evidence_id: &str,
    ) -> Result<bool> {
        let root = root_session_id.to_string();
        let evidence_id = evidence_id.to_string();
        self.db()
            .run(move |conn| {
                let found: Option<i64> = conn
                    .query_row(
                        "WITH RECURSIVE tree(id) AS (
                             SELECT id FROM sessions WHERE id = ?1
                             UNION ALL
                             SELECT s.id FROM sessions s JOIN tree t ON s.parent_session_id = t.id
                         )
                         SELECT 1 FROM evidence e
                         WHERE e.id = ?2
                           AND (e.session_id IN (SELECT id FROM tree)
                                OR EXISTS (SELECT 1 FROM evidence_links l
                                           WHERE l.evidence_id = e.id
                                             AND l.session_id IN (SELECT id FROM tree)))
                         LIMIT 1",
                        params![root, evidence_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                Ok(found.is_some())
            })
            .await
    }

    /// 把证据 id 回填到工具调用记录（按内部记录 id）。
    pub async fn attach_tool_evidence(&self, record_id: &str, evidence_id: &str) -> Result<()> {
        let record_id = record_id.to_string();
        let evidence_id = evidence_id.to_string();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "UPDATE tool_calls SET evidence_id = ?2 WHERE id = ?1",
                    params![record_id, evidence_id],
                )?;
                Ok(())
            })
            .await
    }
}

/// 落盘（临时文件 + rename），同一 hash 已存在时跳过写入。
async fn write_content_addressed(dir: &Path, path: &Path, bytes: &[u8]) -> Result<()> {
    if tokio::fs::try_exists(path).await.unwrap_or(false) {
        return Ok(());
    }
    tokio::fs::create_dir_all(dir).await?;
    let temp = dir.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        wc_core::ids::new_id("w")
    ));
    tokio::fs::write(&temp, bytes).await?;
    if let Err(error) = tokio::fs::rename(&temp, path).await {
        // 竞争条件下另一个写入者可能已经落好了同名文件。
        if tokio::fs::try_exists(path).await.unwrap_or(false) {
            let _ = tokio::fs::remove_file(&temp).await;
            return Ok(());
        }
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(error.into());
    }
    Ok(())
}

fn row_to_evidence(row: &rusqlite::Row<'_>) -> rusqlite::Result<EvidenceRow> {
    Ok(EvidenceRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        kind: row.get(2)?,
        path: row.get(3)?,
        sha256: row.get(4)?,
        bytes: row.get(5)?,
        mime: row.get(6)?,
        created_at: row.get(7)?,
        run_id: row.get(9)?,
        tool_call_id: row.get(10)?,
        meta_json: row.get(11)?,
    })
}

fn get_evidence_sync(conn: &rusqlite::Connection, id: &str) -> Result<Option<EvidenceRow>> {
    Ok(conn
        .query_row(
            "SELECT e.id, e.session_id, e.kind, e.path, e.sha256, e.bytes, e.mime, e.created_at,
                    e.path,
                    (SELECT l.run_id FROM evidence_links l WHERE l.evidence_id = e.id
                      ORDER BY l.created_at DESC, l.id DESC LIMIT 1),
                    (SELECT l.tool_call_id FROM evidence_links l WHERE l.evidence_id = e.id
                      ORDER BY l.created_at DESC, l.id DESC LIMIT 1),
                    (SELECT l.meta_json FROM evidence_links l WHERE l.evidence_id = e.id
                      ORDER BY l.created_at DESC, l.id DESC LIMIT 1)
             FROM evidence e WHERE e.id = ?1",
            params![id],
            row_to_evidence,
        )
        .optional()?)
}

/// 存储回收报告（`wind-chalk gc` 用）。
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct GcReport {
    /// 删掉的证据行（无任何关联引用且超过保留期）
    pub evidence_rows_removed: usize,
    /// 删掉的 `data/evidence/` 孤儿文件
    pub evidence_files_removed: usize,
    /// 删掉的 `data/files/` 孤儿附件文件
    pub attachment_files_removed: usize,
}

impl SqliteStore {
    /// 回收存储（§6.2）：删掉「无任何关联引用（`evidence_links`/`finding_evidence`）且早于
    /// `cutoff_rfc3339`」的证据行，再删掉两个内容寻址目录里不再被任何行引用的孤儿文件。
    pub async fn gc_storage(
        &self,
        evidence_dir: &Path,
        files_dir: &Path,
        cutoff_rfc3339: &str,
    ) -> Result<GcReport> {
        let cutoff = cutoff_rfc3339.to_string();
        let rows_removed = self
            .db()
            .run(move |conn| {
                let changed = conn.execute(
                    "DELETE FROM evidence
                     WHERE created_at < ?1
                       AND NOT EXISTS (SELECT 1 FROM evidence_links l WHERE l.evidence_id = evidence.id)
                       AND NOT EXISTS (SELECT 1 FROM finding_evidence f WHERE f.evidence_id = evidence.id)",
                    params![cutoff],
                )?;
                Ok(changed)
            })
            .await?;

        let evidence_refs: Vec<String> = self
            .db()
            .run(|conn| {
                let mut statement = conn.prepare("SELECT DISTINCT sha256 FROM evidence")?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                let mut list = Vec::new();
                for row in rows {
                    list.push(row?);
                }
                Ok(list)
            })
            .await?;
        let attachment_refs: Vec<String> = self
            .db()
            .run(|conn| {
                let mut statement = conn.prepare("SELECT DISTINCT sha256 FROM attachments")?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                let mut list = Vec::new();
                for row in rows {
                    list.push(row?);
                }
                Ok(list)
            })
            .await?;

        let evidence_dir = evidence_dir.to_path_buf();
        let files_dir = files_dir.to_path_buf();
        let evidence_files_removed = tokio::task::spawn_blocking(move || {
            sweep_orphans(&evidence_dir, &evidence_refs, Duration::from_secs(3600))
        })
        .await
        .unwrap_or(0);
        let attachment_files_removed = tokio::task::spawn_blocking(move || {
            sweep_orphans(&files_dir, &attachment_refs, Duration::from_secs(3600))
        })
        .await
        .unwrap_or(0);
        Ok(GcReport {
            evidence_rows_removed: rows_removed,
            evidence_files_removed,
            attachment_files_removed,
        })
    }
}

/// 删除目录中不被引用、且符合内容寻址文件命名（64 位十六进制）的孤儿文件；返回删除数量。
///
/// - 跳过所有 `.tmp` 开头的临时文件（正在写入的内容寻址临时文件永远不删）；
/// - 跳过最近 `min_age` 内新建的文件（避免误删并发写入/刚开始落盘的文件）。
fn sweep_orphans(dir: &Path, referenced: &[String], min_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(".tmp") {
            continue;
        }
        if name.len() != 64 || !name.chars().all(|ch| ch.is_ascii_hexdigit()) {
            continue;
        }
        if referenced.iter().any(|sha| sha == &name) {
            continue;
        }
        if let Ok(metadata) = entry.metadata()
            && let Ok(modified) = metadata.modified()
            && now.duration_since(modified).unwrap_or_default() < min_age
        {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

impl SqliteStore {
    /// 测试/诊断用：直接列全部证据的 sha256（含重复）。
    pub async fn all_evidence_shas(&self) -> Result<Vec<String>> {
        self.db()
            .run(|conn| {
                let mut statement = conn.prepare("SELECT sha256 FROM evidence")?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                let mut list = Vec::new();
                for row in rows {
                    list.push(row?);
                }
                Ok(list)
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

    async fn seed_session(store: &SqliteStore, id: &str, parent: Option<&str>) {
        let id = id.to_string();
        let parent = parent.map(str::to_string);
        store
            .db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO sessions(id, title, status, created_at, updated_at, parent_session_id)
                     VALUES (?1, 't', 'active', '2026-01-01', '2026-01-01', ?2)",
                    params![id, parent],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    fn input(session: &str, run: &str, tool: &str, text: &str) -> NewEvidence {
        NewEvidence {
            session_id: session.into(),
            run_id: Some(run.into()),
            tool_call_id: Some(tool.into()),
            node_key: None,
            kind: "tool_output".into(),
            bytes: text.as_bytes().to_vec(),
            mime: Some("text/plain".into()),
            meta_json: Some(format!("{{\"url\":\"{text}\"}}")),
        }
    }

    #[tokio::test]
    async fn same_content_reuses_row_but_records_each_link() {
        let dir = tempfile::tempdir().unwrap();
        let store = store();
        seed_session(&store, "s_1", None).await;
        let first = store
            .write_evidence(dir.path(), input("s_1", "r_1", "call_1", "same"))
            .await
            .unwrap();
        let second = store
            .write_evidence(dir.path(), input("s_1", "r_2", "call_2", "same"))
            .await
            .unwrap();
        assert_eq!(first.id, second.id, "内容去重应复用主表行");
        assert_eq!(store.all_evidence_shas().await.unwrap().len(), 1);

        let r1 = store.evidence_ids_for_run("r_1").await.unwrap();
        let r2 = store.evidence_ids_for_run("r_2").await.unwrap();
        assert_eq!(r1, vec![first.id.clone()]);
        assert_eq!(r2, vec![first.id.clone()], "跨 run 相同内容也能查到关联");
    }

    #[tokio::test]
    async fn evidence_for_session_covers_child_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let store = store();
        seed_session(&store, "root", None).await;
        seed_session(&store, "child", Some("root")).await;
        let row = store
            .write_evidence(dir.path(), input("child", "r_sub", "call_1", "from-child"))
            .await
            .unwrap();
        let list = store.evidence_for_session("root").await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, row.id);
        assert!(store.evidence_in_session_tree("root", &row.id).await.unwrap());
    }

    #[tokio::test]
    async fn gc_removes_only_unlinked_old_rows_and_spares_recent_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = store();
        seed_session(&store, "s_1", None).await;
        let row = store
            .write_evidence(dir.path(), input("s_1", "r_1", "call_1", "keep"))
            .await
            .unwrap();
        // 无关联的旧行
        store
            .db()
            .run(|conn| {
                conn.execute(
                    "INSERT INTO evidence(id, session_id, kind, sha256, path, bytes, mime, created_at)
                     VALUES ('ev_orphan', 's_1', 'tool_output', 'orphansha', 'p', 1, 'text', '2020-01-01T00:00:00Z')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        // 正在写入的临时文件（刚建，且 .tmp 前缀）绝不能被删
        let temp = dir.path().join(".tmp-9999-w_test");
        std::fs::write(&temp, b"in progress").unwrap();
        let report = store
            .gc_storage(dir.path(), dir.path(), "2026-01-01T00:00:00Z")
            .await
            .unwrap();
        assert_eq!(report.evidence_rows_removed, 1);
        assert!(store.get_evidence("ev_orphan").await.unwrap().is_none(), "无关联旧行应被回收");
        assert!(store.get_evidence(&row.id).await.unwrap().is_some(), "有 link 的证据行保留");
        assert!(temp.exists(), "临时文件不得被清理");
        assert!(
            dir.path().join(&row.sha256).exists(),
            "被引用内容文件保留"
        );
    }
}
