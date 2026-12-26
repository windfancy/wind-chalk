//! `ChannelStore` 的 SQLite 实现（§3.5：事务内取号、游标与读取同事务）。
//!
//! 取号规则：`UPDATE sessions SET next_seq = next_seq + 1 WHERE id = ? RETURNING next_seq`
//! 与 `INSERT INTO channel_messages` 在同一 `BEGIN IMMEDIATE` 事务内完成，
//! 因此并发发布不会重号，广播顺序（由写线程保证）也等于落库顺序。

use async_trait::async_trait;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, params_from_iter};

use wc_channel::{ChannelError, ChannelStore};
use wc_core::{Channel, ChannelFilter, ChannelMessage, NewChannelMessage};

use crate::db::Db;
use crate::{Result, StoreError};

/// SQLite 仓储（M0 只实现会话创建与通道；其余仓储随里程碑补齐）。
#[derive(Clone)]
pub struct SqliteStore {
    db: Db,
}

impl SqliteStore {
    /// 包装一个已打开的数据库。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 底层数据库句柄（其余仓储实现与维护任务共用）。
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// 新建会话（M1 的会话 API 会走更完整的路径；这是 M0 通道/SSE 所需的最小写入）。
    pub async fn create_session(
        &self,
        session_id: &str,
        title: Option<&str>,
        cwd: Option<&str>,
    ) -> Result<()> {
        let session_id = session_id.to_string();
        let title = title.map(str::to_string);
        let cwd = cwd.map(str::to_string);
        self.db
            .run(move |conn| {
                let now = wc_core::clock::now_rfc3339();
                conn.execute(
                    "INSERT INTO sessions(id, title, cwd, status, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'idle', ?4, ?4)",
                    params![session_id, title, cwd, now],
                )?;
                Ok(())
            })
            .await
    }

    /// 新建子代理会话（`kind='subagent'`，session 列表默认不展示）。
    pub async fn create_subagent_session(
        &self,
        session_id: &str,
        title: Option<&str>,
        cwd: Option<&str>,
        parent_session_id: &str,
        role: &str,
    ) -> Result<()> {
        let session_id = session_id.to_string();
        let title = title.map(str::to_string);
        let cwd = cwd.map(str::to_string);
        let parent_session_id = parent_session_id.to_string();
        let role = role.to_string();
        self.db
            .run(move |conn| {
                let now = wc_core::clock::now_rfc3339();
                conn.execute(
                    "INSERT INTO sessions(id, title, cwd, status, created_at, updated_at, parent_session_id, kind, subagent_role)
                     VALUES (?1, ?2, ?3, 'idle', ?4, ?4, ?5, 'subagent', ?6)",
                    params![session_id, title, cwd, now, parent_session_id, role],
                )?;
                Ok(())
            })
            .await
    }

    /// 会话当前已分配的最大 `seq`（0 表示还没有消息）。
    pub async fn session_next_seq(&self, session_id: &str) -> Result<i64> {
        let session_id = session_id.to_string();
        self.db
            .run(move |conn| {
                let value: Option<i64> = conn
                    .query_row(
                        "SELECT next_seq FROM sessions WHERE id = ?1",
                        params![session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                value.ok_or(StoreError::SessionNotFound(session_id))
            })
            .await
    }

    /// 会话是否存在（健康检查/诊断用）。
    pub async fn session_exists(&self, session_id: &str) -> Result<bool> {
        let session_id = session_id.to_string();
        self.db
            .run(move |conn| {
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM sessions WHERE id = ?1",
                    params![session_id],
                    |row| row.get(0),
                )?;
                Ok(count > 0)
            })
            .await
    }
}

fn map_channel_error(error: StoreError) -> ChannelError {
    match error {
        StoreError::SessionNotFound(session) => ChannelError::SessionNotFound(session),
        other => ChannelError::Store(other.to_string()),
    }
}

#[async_trait]
impl ChannelStore for SqliteStore {
    async fn append_batch(
        &self,
        items: Vec<NewChannelMessage>,
    ) -> std::result::Result<Vec<ChannelMessage>, ChannelError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        self.db
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let mut saved = Vec::with_capacity(items.len());
                for item in items {
                    let seq: i64 = transaction
                        .query_row(
                            "UPDATE sessions SET next_seq = next_seq + 1 WHERE id = ?1
                             RETURNING next_seq",
                            params![item.session_id],
                            |row| row.get(0),
                        )
                        .optional()?
                        .ok_or_else(|| StoreError::SessionNotFound(item.session_id.clone()))?;

                    let created_at = wc_core::clock::now_rfc3339();
                    let payload_json = serde_json::to_string(&item.payload).map_err(|error| {
                        StoreError::Migration(format!("payload 序列化失败: {error}"))
                    })?;
                    transaction.execute(
                        "INSERT INTO channel_messages(seq, session_id, run_id, channel, kind, actor,
                                                      task_id, corr_id, payload_json, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                        params![
                            seq,
                            item.session_id,
                            item.run_id,
                            item.channel.as_str(),
                            item.kind,
                            item.actor,
                            item.task_id,
                            item.corr_id,
                            payload_json,
                            created_at,
                        ],
                    )?;

                    saved.push(ChannelMessage {
                        seq,
                        session_id: item.session_id,
                        run_id: item.run_id,
                        channel: item.channel,
                        kind: item.kind,
                        actor: item.actor,
                        task_id: item.task_id,
                        corr_id: item.corr_id,
                        ts: wc_core::clock::now_ms() as i64,
                        payload: item.payload,
                    });
                }
                transaction.commit()?;
                Ok(saved)
            })
            .await
            .map_err(map_channel_error)
    }

    async fn read_after(
        &self,
        session_id: &str,
        after_seq: i64,
        filter: &ChannelFilter,
        limit: usize,
    ) -> std::result::Result<Vec<ChannelMessage>, ChannelError> {
        let session_id = session_id.to_string();
        let filter = filter.clone();
        let limit = clamp_limit(limit);
        self.db
            .run(move |conn| query_messages(conn, &session_id, after_seq, &filter, limit))
            .await
            .map_err(map_channel_error)
    }

    async fn read_and_advance(
        &self,
        session_id: &str,
        consumer: &str,
        filter: &ChannelFilter,
        limit: usize,
    ) -> std::result::Result<Vec<ChannelMessage>, ChannelError> {
        let session_id = session_id.to_string();
        let consumer = consumer.to_string();
        let filter = filter.clone();
        let limit = clamp_limit(limit);
        self.db
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let cursor: i64 = transaction
                    .query_row(
                        "SELECT last_seq FROM channel_cursors WHERE session_id = ?1 AND consumer = ?2",
                        params![session_id, consumer],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(0);

                let messages = query_messages(&transaction, &session_id, cursor, &filter, limit)?;

                if let Some(last) = messages.last() {
                    // 读取与游标推进在同一事务：重复投递不会重复应用（§3.5）。
                    transaction.execute(
                        "INSERT INTO channel_cursors(session_id, consumer, last_seq, updated_at)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT(session_id, consumer) DO UPDATE SET
                             last_seq = excluded.last_seq,
                             updated_at = excluded.updated_at",
                        params![
                            session_id,
                            consumer,
                            last.seq,
                            wc_core::clock::now_rfc3339()
                        ],
                    )?;
                }
                transaction.commit()?;
                Ok(messages)
            })
            .await
            .map_err(map_channel_error)
    }

    async fn cursor(
        &self,
        session_id: &str,
        consumer: &str,
    ) -> std::result::Result<i64, ChannelError> {
        let session_id = session_id.to_string();
        let consumer = consumer.to_string();
        self.db
            .run(move |conn| {
                let cursor: Option<i64> = conn
                    .query_row(
                        "SELECT last_seq FROM channel_cursors WHERE session_id = ?1 AND consumer = ?2",
                        params![session_id, consumer],
                        |row| row.get(0),
                    )
                    .optional()?;
                Ok(cursor.unwrap_or(0))
            })
            .await
            .map_err(map_channel_error)
    }
}

fn clamp_limit(limit: usize) -> usize {
    limit.clamp(1, 500)
}

impl SqliteStore {
    /// 通道消息全文检索（payload_json / kind / actor 的 LIKE；可按会话过滤；返回最近的在前倒序变正序）。
    pub async fn search_channel(
        &self,
        query: &str,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<wc_core::ChannelMessage>> {
        let pattern = format!(
            "%{}%",
            query
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let session = session_id.map(str::to_string);
        let limit = limit.clamp(1, 500) as i64;
        self.db
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT seq, session_id, run_id, channel, kind, actor, task_id, corr_id, payload_json, created_at
                     FROM channel_messages
                     WHERE (?1 IS NULL OR session_id = ?1)
                       AND (payload_json LIKE ?2 ESCAPE '\\' OR kind LIKE ?2 ESCAPE '\\' OR actor LIKE ?2 ESCAPE '\\')
                     ORDER BY created_at DESC, seq DESC LIMIT ?3",
                )?;
                let rows = statement.query_map(params![session, pattern, limit], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, String>(9)?,
                    ))
                })?;
                let mut messages = Vec::new();
                for row in rows {
                    let (
                        seq,
                        session_id,
                        run_id,
                        channel_text,
                        kind,
                        actor,
                        task_id,
                        corr_id,
                        payload_json,
                        created_at,
                    ) = row?;
                    let Some(channel) = Channel::parse(&channel_text) else {
                        continue;
                    };
                    let payload: serde_json::Value =
                        serde_json::from_str(&payload_json).unwrap_or(serde_json::Value::Null);
                    let ts = wc_core::clock::parse_rfc3339_ms(&created_at).unwrap_or(0) as i64;
                    messages.push(ChannelMessage {
                        seq,
                        session_id,
                        run_id,
                        channel,
                        kind,
                        actor,
                        task_id,
                        corr_id,
                        ts,
                        payload,
                    });
                }
                messages.reverse();
                Ok(messages)
            })
            .await
    }
}

fn query_messages(
    conn: &Connection,
    session_id: &str,
    after_seq: i64,
    filter: &ChannelFilter,
    limit: usize,
) -> Result<Vec<ChannelMessage>> {
    let mut sql = String::from(
        "SELECT seq, session_id, run_id, channel, kind, actor, task_id, corr_id, payload_json, created_at
         FROM channel_messages WHERE session_id = ?1 AND seq > ?2",
    );
    let mut values: Vec<Value> = vec![
        Value::Text(session_id.to_string()),
        Value::Integer(after_seq),
    ];

    if let Some(channel) = filter.channel {
        values.push(Value::Text(channel.as_str().to_string()));
        sql.push_str(&format!(" AND channel = ?{}", values.len()));
    }
    if let Some(kind) = &filter.kind {
        values.push(Value::Text(kind.clone()));
        sql.push_str(&format!(" AND kind = ?{}", values.len()));
    }
    if let Some(task_id) = &filter.task_id {
        values.push(Value::Text(task_id.clone()));
        sql.push_str(&format!(" AND task_id = ?{}", values.len()));
    }
    if let Some(corr_id) = &filter.corr_id {
        values.push(Value::Text(corr_id.clone()));
        sql.push_str(&format!(" AND corr_id = ?{}", values.len()));
    }
    values.push(Value::Integer(limit as i64));
    sql.push_str(&format!(" ORDER BY seq ASC LIMIT ?{}", values.len()));

    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values), |row| {
        let seq: i64 = row.get(0)?;
        let session_id: String = row.get(1)?;
        let run_id: Option<String> = row.get(2)?;
        let channel_text: String = row.get(3)?;
        let kind: String = row.get(4)?;
        let actor: String = row.get(5)?;
        let task_id: Option<String> = row.get(6)?;
        let corr_id: Option<String> = row.get(7)?;
        let payload_json: String = row.get(8)?;
        let created_at: String = row.get(9)?;
        Ok((
            seq,
            session_id,
            run_id,
            channel_text,
            kind,
            actor,
            task_id,
            corr_id,
            payload_json,
            created_at,
        ))
    })?;

    let mut messages = Vec::new();
    for row in rows {
        let (
            seq,
            session_id,
            run_id,
            channel_text,
            kind,
            actor,
            task_id,
            corr_id,
            payload_json,
            created_at,
        ) = row?;
        let channel = Channel::parse(&channel_text).ok_or_else(|| {
            StoreError::Migration(format!("通道行含未知 channel: {channel_text}"))
        })?;
        let payload: serde_json::Value = serde_json::from_str(&payload_json)
            .map_err(|error| StoreError::Migration(format!("通道行 payload 不是 JSON: {error}")))?;
        let ts = wc_core::clock::parse_rfc3339_ms(&created_at).unwrap_or(0) as i64;
        messages.push(ChannelMessage {
            seq,
            session_id,
            run_id,
            channel,
            kind,
            actor,
            task_id,
            corr_id,
            ts,
            payload,
        });
    }
    Ok(messages)
}

#[cfg(test)]
mod search_tests {
    use super::*;

    #[tokio::test]
    async fn search_channel_matches_payload_kind_and_actor_and_filters_session() {
        let db = Db::open_in_memory().unwrap();
        db.run_sync(|conn| {
            crate::migrations::apply(conn)?;
            Ok(())
        })
        .unwrap();
        let store = SqliteStore::new(db);
        store.create_session("s_1", None, None).await.unwrap();
        store.create_session("s_2", None, None).await.unwrap();
        let writer = wc_channel::ChannelWriter::spawn(
            std::sync::Arc::new(store.clone()),
            wc_channel::ChannelBus::new(8),
        );
        writer
            .publish_ack(wc_core::NewChannelMessage::new(
                "s_1",
                Channel::Execution,
                "tool.result",
                "execution_manager",
                serde_json::json!({ "summary": "needle in payload" }),
            ))
            .await
            .unwrap();
        writer
            .publish_ack(wc_core::NewChannelMessage::new(
                "s_2",
                Channel::System,
                "notice",
                "run_manager",
                serde_json::json!({ "text": "another needle" }),
            ))
            .await
            .unwrap();
        writer.flush().await.unwrap();

        let hits = store.search_channel("needle", None, 10).await.unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits[0].seq <= hits[1].seq, "结果按 seq 正序");

        let only_one = store
            .search_channel("needle", Some("s_1"), 10)
            .await
            .unwrap();
        assert_eq!(only_one.len(), 1);
        assert_eq!(only_one[0].session_id, "s_1");

        let by_kind = store.search_channel("tool.result", None, 10).await.unwrap();
        assert_eq!(by_kind.len(), 1);
        assert_eq!(by_kind[0].kind, "tool.result");

        assert!(
            store
                .search_channel("no-such-text", None, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use wc_channel::ChannelBus;

    fn store() -> SqliteStore {
        let db = Db::open_in_memory().unwrap();
        db.run_sync(|conn| {
            crate::migrations::apply(conn)?;
            Ok(())
        })
        .unwrap();
        SqliteStore::new(db)
    }

    fn notice(session: &str, text: &str) -> NewChannelMessage {
        NewChannelMessage::new(
            session,
            Channel::System,
            "notice",
            "run_manager",
            serde_json::json!({ "code": "t", "text": text, "level": "info" }),
        )
    }

    #[tokio::test]
    async fn append_batch_allocates_seq_in_one_transaction() {
        let store = store();
        store
            .create_session("s_1", Some("demo"), None)
            .await
            .unwrap();

        let saved = store
            .append_batch(vec![
                notice("s_1", "a"),
                notice("s_1", "b"),
                notice("s_1", "c"),
            ])
            .await
            .unwrap();
        assert_eq!(
            saved.iter().map(|m| m.seq).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(store.session_next_seq("s_1").await.unwrap(), 3);
    }

    #[tokio::test]
    async fn append_to_missing_session_fails_atomically() {
        let store = store();
        store.create_session("s_1", None, None).await.unwrap();

        let error = store
            .append_batch(vec![notice("s_1", "ok"), notice("s_missing", "boom")])
            .await
            .unwrap_err();
        assert!(matches!(error, ChannelError::SessionNotFound(_)), "{error}");
        // 整批回滚：s_1 的 next_seq 不应被推进，也没有落库行
        assert_eq!(store.session_next_seq("s_1").await.unwrap(), 0);
        let rows = store
            .read_after("s_1", 0, &ChannelFilter::default(), 10)
            .await
            .unwrap();
        assert!(rows.is_empty(), "失败批次不应留下部分写入");
    }

    #[tokio::test]
    async fn seq_continues_across_runs_and_filters_work() {
        let store = store();
        store.create_session("s_1", None, None).await.unwrap();
        store
            .append_batch(vec![
                NewChannelMessage::new(
                    "s_1",
                    Channel::Plan,
                    "task.created",
                    "plan_manager",
                    serde_json::json!({"task_id": "T1"}),
                )
                .with_run("r_1")
                .with_task("T1")
                .with_corr("call_1"),
                notice("s_1", "hello").with_run("r_1"),
            ])
            .await
            .unwrap();

        let plan = store
            .read_after(
                "s_1",
                0,
                &ChannelFilter {
                    channel: Some(Channel::Plan),
                    ..Default::default()
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].seq, 1);
        assert_eq!(plan[0].task_id.as_deref(), Some("T1"));
        assert_eq!(plan[0].run_id.as_deref(), Some("r_1"));
        assert_eq!(plan[0].ts, plan[0].ts.max(1), "ts 应为毫秒时间戳");

        let by_corr = store
            .read_after(
                "s_1",
                0,
                &ChannelFilter {
                    corr_id: Some("call_1".into()),
                    ..Default::default()
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(by_corr.len(), 1);

        let after_first = store
            .read_after("s_1", 1, &ChannelFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(after_first.len(), 1);
        assert_eq!(after_first[0].seq, 2);
    }

    #[tokio::test]
    async fn read_and_advance_is_idempotent_and_persists_cursor() {
        let store = store();
        store.create_session("s_1", None, None).await.unwrap();
        for index in 0..3 {
            store
                .append_batch(vec![notice("s_1", &format!("m{index}"))])
                .await
                .unwrap();
        }

        let first = store
            .read_and_advance("s_1", "plan_manager", &ChannelFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(first.len(), 3);
        assert_eq!(store.cursor("s_1", "plan_manager").await.unwrap(), 3);

        let second = store
            .read_and_advance("s_1", "plan_manager", &ChannelFilter::default(), 10)
            .await
            .unwrap();
        assert!(second.is_empty(), "游标已推进后不得重复返回");

        // 另一个消费者独立游标
        let other = store
            .read_and_advance("s_1", "ui", &ChannelFilter::default(), 2)
            .await
            .unwrap();
        assert_eq!(other.len(), 2);
        assert_eq!(store.cursor("s_1", "ui").await.unwrap(), 2);
    }

    #[tokio::test]
    async fn writer_and_store_round_trip_through_bus() {
        let store = std::sync::Arc::new(store());
        store.create_session("s_1", None, None).await.unwrap();
        let bus = ChannelBus::new(16);
        let mut receiver = bus.subscribe();
        let writer = wc_channel::ChannelWriter::spawn(store.clone(), bus.clone());

        let saved = writer.publish_ack(notice("s_1", "live")).await.unwrap();
        assert_eq!(saved.seq, 1);

        match wc_channel::BusEvent::from_result(receiver.recv().await) {
            wc_channel::BusEvent::Message(message) => {
                assert_eq!(message.seq, 1);
                assert_eq!(message.payload["text"], "live");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // 落库即事实源：回读能看到同一条
        let replayed = store
            .read_after("s_1", 0, &ChannelFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0].payload["text"], "live");
    }
}
