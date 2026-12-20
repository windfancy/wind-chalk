//! 证据账本（§6.2）：内容寻址落盘 + 去重 + 引用计数。
//!
//! 布局：`data/evidence/<sha256>`（临时文件 + rename 原子落盘）；同一
//! `(session_id, sha256, kind)` 复用同一条记录并把 `ref_count` 加一，避免
//! 重复输出把库撑大。

use std::path::Path;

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
    /// `tool_output` / `artifact` / `test` / `file`。
    pub kind: String,
    pub bytes: Vec<u8>,
    pub mime: Option<String>,
    pub meta_json: Option<String>,
}

/// 证据行。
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
    pub ref_count: i64,
}

impl SqliteStore {
    /// 写入证据：算 hash → 落文件 → 写（或复用）行。
    pub async fn write_evidence(&self, dir: &Path, input: NewEvidence) -> Result<EvidenceRow> {
        let sha256 = hex::encode(Sha256::digest(&input.bytes));
        let path = dir.join(&sha256);
        write_content_addressed(dir, &path, &input.bytes).await?;

        let id = wc_core::ids::new_id("ev");
        let now = wc_core::clock::now_rfc3339();
        let relative = format!("evidence/{sha256}");
        let bytes = input.bytes.len() as i64;
        let sha_for_query = sha256.clone();

        let row = self
            .db()
            .run(move |conn| {
                // 同一会话同一内容同一类型 → 复用行并加引用计数。
                let existing: Option<String> = conn
                    .query_row(
                        "SELECT id FROM evidence WHERE session_id = ?1 AND sha256 = ?2 AND kind = ?3 LIMIT 1",
                        params![input.session_id, sha_for_query, input.kind],
                        |row| row.get(0),
                    )
                    .optional()?;
                let id = match existing {
                    Some(existing) => {
                        conn.execute(
                            "UPDATE evidence SET ref_count = ref_count + 1 WHERE id = ?1",
                            params![existing],
                        )?;
                        existing
                    }
                    None => {
                        conn.execute(
                            "INSERT INTO evidence(id, session_id, run_id, tool_call_id, kind, path, sha256,
                                                  bytes, mime, meta_json, created_at, ref_count)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1)",
                            params![
                                id,
                                input.session_id,
                                input.run_id,
                                input.tool_call_id,
                                input.kind,
                                relative,
                                sha256,
                                bytes,
                                input.mime,
                                input.meta_json,
                                now,
                            ],
                        )?;
                        id
                    }
                };
                get_evidence_sync(conn, &id)?.ok_or_else(|| StoreError::Migration("证据写入后读不回".into()))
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

    /// 某会话的全部证据（新的在前）。
    pub async fn evidence_for_session(&self, session_id: &str) -> Result<Vec<EvidenceRow>> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT id, session_id, run_id, tool_call_id, kind, path, sha256, bytes, mime,
                            meta_json, created_at, ref_count
                     FROM evidence WHERE session_id = ?1 ORDER BY created_at DESC, id DESC",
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

    /// 某次运行的证据 id 列表（judge 只能引用这些）。
    pub async fn evidence_ids_for_run(&self, run_id: &str) -> Result<Vec<String>> {
        let run_id = run_id.to_string();
        self.db()
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT id FROM evidence WHERE run_id = ?1 ORDER BY created_at ASC, id ASC",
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

    /// 把证据 id 回填到工具调用记录。
    pub async fn attach_tool_evidence(&self, tool_call_id: &str, evidence_id: &str) -> Result<()> {
        let tool_call_id = tool_call_id.to_string();
        let evidence_id = evidence_id.to_string();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "UPDATE tool_calls SET evidence_id = ?2 WHERE id = ?1",
                    params![tool_call_id, evidence_id],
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
        run_id: row.get(2)?,
        tool_call_id: row.get(3)?,
        kind: row.get(4)?,
        path: row.get(5)?,
        sha256: row.get(6)?,
        bytes: row.get(7)?,
        mime: row.get(8)?,
        meta_json: row.get(9)?,
        created_at: row.get(10)?,
        ref_count: row.get(11)?,
    })
}

fn get_evidence_sync(conn: &rusqlite::Connection, id: &str) -> Result<Option<EvidenceRow>> {
    Ok(conn
        .query_row(
            "SELECT id, session_id, run_id, tool_call_id, kind, path, sha256, bytes, mime,
                    meta_json, created_at, ref_count
             FROM evidence WHERE id = ?1",
            params![id],
            row_to_evidence,
        )
        .optional()?)
}

/// 存储回收报告（`wind-chalk gc` 用）。
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct GcReport {
    /// 删掉的证据行（会话已不存在且超过保留期）
    pub evidence_rows_removed: usize,
    /// 删掉的 `data/evidence/` 孤儿文件
    pub evidence_files_removed: usize,
    /// 删掉的 `data/files/` 孤儿附件文件
    pub attachment_files_removed: usize,
}

impl SqliteStore {
    /// 回收存储（§6.2）：删掉「会话已不存在且早于 `cutoff_rfc3339`」的证据行，
    /// 再删掉两个内容寻址目录里不再被任何行引用的孤儿文件（不动被引用的文件）。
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
                       AND ref_count <= 0",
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

        let evidence_files_removed = sweep_orphans(evidence_dir, &evidence_refs);
        let attachment_files_removed = sweep_orphans(files_dir, &attachment_refs);
        Ok(GcReport {
            evidence_rows_removed: rows_removed,
            evidence_files_removed,
            attachment_files_removed,
        })
    }
}

/// 删除目录中不被引用、且不是临时文件的文件；返回删除数量。
fn sweep_orphans(dir: &Path, referenced: &[String]) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".tmp") || referenced.iter().any(|sha| sha == &name) {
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

    fn input(session: &str, kind: &str, text: &str) -> NewEvidence {
        NewEvidence {
            session_id: session.into(),
            run_id: Some("r_1".into()),
            tool_call_id: None,
            kind: kind.into(),
            bytes: text.as_bytes().to_vec(),
            mime: Some("text/plain".into()),
            meta_json: Some(serde_json::json!({ "test": true }).to_string()),
        }
    }

    #[tokio::test]
    async fn evidence_is_content_addressed_and_written_atomically() {
        let store = store();
        let dir = tempfile::tempdir().unwrap();
        let evidence_dir = dir.path().join("evidence");
        let row = store
            .write_evidence(&evidence_dir, input("s_1", "tool_output", "hello evidence"))
            .await
            .unwrap();
        assert!(row.id.starts_with("ev_"));
        assert_eq!(row.sha256.len(), 64);
        assert_eq!(row.bytes, 14);
        assert_eq!(row.ref_count, 1);

        // 文件存在且内容一致，文件名就是 sha256
        let file = evidence_dir.join(&row.sha256);
        assert!(file.is_file());
        assert_eq!(std::fs::read(&file).unwrap(), b"hello evidence");
    }

    #[tokio::test]
    async fn identical_content_in_same_session_reuses_the_row() {
        let store = store();
        let dir = tempfile::tempdir().unwrap();
        let evidence_dir = dir.path().join("evidence");

        let first = store
            .write_evidence(&evidence_dir, input("s_1", "tool_output", "same"))
            .await
            .unwrap();
        let second = store
            .write_evidence(&evidence_dir, input("s_1", "tool_output", "same"))
            .await
            .unwrap();
        assert_eq!(first.id, second.id, "同会话同内容同类型应复用");
        assert_eq!(second.ref_count, 2);

        // 不同类型要分开存（验收证据 vs 工具输出）
        let third = store
            .write_evidence(&evidence_dir, input("s_1", "test", "same"))
            .await
            .unwrap();
        assert_ne!(third.id, first.id);
        // 不同会话也分开
        let other_session = store
            .write_evidence(&evidence_dir, input("s_2", "tool_output", "same"))
            .await
            .unwrap();
        assert_ne!(other_session.id, first.id);
    }

    #[tokio::test]
    async fn evidence_ids_for_run_are_ordered_and_filtered() {
        let store = store();
        let dir = tempfile::tempdir().unwrap();
        let evidence_dir = dir.path().join("evidence");
        let first = store
            .write_evidence(&evidence_dir, input("s_1", "tool_output", "one"))
            .await
            .unwrap();
        let second = store
            .write_evidence(&evidence_dir, input("s_1", "test", "two"))
            .await
            .unwrap();

        let ids = store.evidence_ids_for_run("r_1").await.unwrap();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&first.id) && ids.contains(&second.id));
        assert!(
            store
                .evidence_ids_for_run("r_other")
                .await
                .unwrap()
                .is_empty()
        );

        let rows = store.evidence_for_session("s_1").await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].created_at.len() >= 20);
    }

    #[tokio::test]
    async fn attach_tool_evidence_links_the_tool_call() {
        let store = store();
        let dir = tempfile::tempdir().unwrap();
        let evidence_dir = dir.path().join("evidence");
        let row = store
            .write_evidence(&evidence_dir, input("s_1", "tool_output", "linked"))
            .await
            .unwrap();
        store
            .record_tool_call(
                "call_1",
                "s_1",
                Some("r_1"),
                "bash",
                "{}",
                "medium",
                "ok",
                Some(5),
            )
            .await
            .unwrap();
        store.attach_tool_evidence("call_1", &row.id).await.unwrap();

        let linked: Option<String> = store
            .db()
            .run(|conn| {
                Ok(conn
                    .query_row(
                        "SELECT evidence_id FROM tool_calls WHERE id = 'call_1'",
                        [],
                        |row| row.get(0),
                    )
                    .optional()?)
            })
            .await
            .unwrap();
        assert_eq!(linked.as_deref(), Some(row.id.as_str()));
    }

    #[tokio::test]
    async fn gc_storage_removes_orphans_and_keeps_referenced_files() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::Db::open(&dir.path().join("gc.db")).unwrap();
        db.run_sync(|conn| {
            crate::migrations::apply(conn)?;
            Ok(())
        })
        .unwrap();
        let store = SqliteStore::new(db);
        let evidence_dir = dir.path().join("evidence");
        let files_dir = dir.path().join("files");
        std::fs::create_dir_all(&files_dir).unwrap();

        store.create_session("s_1", None, None).await.unwrap();
        let row = store
            .write_evidence(
                &evidence_dir,
                NewEvidence {
                    session_id: "s_1".into(),
                    run_id: None,
                    tool_call_id: None,
                    kind: "tool_output".into(),
                    bytes: b"data-1".to_vec(),
                    mime: None,
                    meta_json: None,
                },
            )
            .await
            .unwrap();
        // 一个被附件引用的文件（挂在另一个会话上）+ 一个孤儿文件
        std::fs::write(files_dir.join("kept-sha"), b"kept").unwrap();
        std::fs::write(files_dir.join("orphan-sha"), b"orphan").unwrap();
        std::fs::write(evidence_dir.join("orphan-ev"), b"orphan").unwrap();
        store.create_session("s_2", None, None).await.unwrap();
        store
            .insert_attachment(crate::NewAttachment {
                id: "att_2".into(),
                session_id: "s_2".into(),
                sha256: "kept-sha".into(),
                bytes: 4,
                mime: "text/plain".into(),
                name: "kept.txt".into(),
            })
            .await
            .unwrap();
        store
            .insert_attachment(crate::NewAttachment {
                id: "att_1".into(),
                session_id: "s_1".into(),
                sha256: "orphan-sha".into(),
                bytes: 4,
                mime: "text/plain".into(),
                name: "a.txt".into(),
            })
            .await
            .unwrap();

        // 删掉 s_1：它的附件行一并删除、证据 ref_count 递减到 0；给一个未来 cutoff 让它过期
        store.delete_session("s_1").await.unwrap();
        let future = wc_core::clock::format_ms(wc_core::clock::now_ms() + 1_000);
        let report = store
            .gc_storage(&evidence_dir, &files_dir, &future)
            .await
            .unwrap();
        assert!(report.evidence_rows_removed >= 1, "{report:?}");
        assert!(report.evidence_files_removed >= 2, "{report:?}");
        assert_eq!(
            report.attachment_files_removed, 1,
            "只删孤儿附件文件: {report:?}"
        );
        assert!(store.all_evidence_shas().await.unwrap().is_empty());
        assert!(!evidence_dir.join(&row.sha256).exists());
        assert!(!evidence_dir.join("orphan-ev").exists());
        assert!(!files_dir.join("orphan-sha").exists());
        assert!(
            files_dir.join("kept-sha").exists(),
            "被附件引用的文件不能删"
        );

        // 保留期内的（未过期）证据行不删
        let past = wc_core::clock::format_ms(1);
        let report = store
            .gc_storage(&evidence_dir, &files_dir, &past)
            .await
            .unwrap();
        assert_eq!(report.evidence_rows_removed, 0);
    }
}
