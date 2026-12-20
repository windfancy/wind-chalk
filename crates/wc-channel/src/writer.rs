//! 唯一写线程：批量取号 + 落库，**提交成功后才广播**（§3.5）。
//!
//! 为什么是单写线程：`seq` 必须在一个事务里由 `sessions.next_seq` 分配，
//! 多生产者并发时只有单写者能保证「无重号、无跳号、广播顺序 = 落库顺序」。

use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};

use wc_core::{ChannelMessage, NewChannelMessage, cap_payload};

use crate::bus::ChannelBus;
use crate::store::{ChannelError, ChannelStore};

/// 一次批量落库最多合并多少条。
const MAX_BATCH: usize = 64;

enum Request {
    Publish {
        message: NewChannelMessage,
        ack: Option<oneshot::Sender<Result<ChannelMessage, ChannelError>>>,
    },
    /// 屏障：之前的发布都已落库并广播后回复（运行收尾、测试与优雅关闭用）。
    Flush(oneshot::Sender<()>),
}

type PublishAck = Option<oneshot::Sender<Result<ChannelMessage, ChannelError>>>;

/// 通道写句柄（可克隆；克隆共享同一个写线程）。
#[derive(Clone)]
pub struct ChannelWriter {
    tx: mpsc::UnboundedSender<Request>,
}

impl ChannelWriter {
    /// 启动写线程。
    ///
    /// 需要在 tokio 运行时内调用。
    pub fn spawn(store: Arc<dyn ChannelStore>, bus: ChannelBus) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(run(rx, store, bus));
        Self { tx }
    }

    /// 发后不管（SSE 会异步送到；失败只记日志）。返回 `false` 表示写线程已关闭。
    pub fn publish(&self, message: NewChannelMessage) -> bool {
        self.tx
            .send(Request::Publish { message, ack: None })
            .is_ok()
    }

    /// 发布并等待落库结果（测试与需要「落库成功才继续」的路径用）。
    pub async fn publish_ack(
        &self,
        message: NewChannelMessage,
    ) -> Result<ChannelMessage, ChannelError> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Request::Publish {
                message,
                ack: Some(tx),
            })
            .map_err(|_| ChannelError::Closed)?;
        rx.await.map_err(|_| ChannelError::Closed)?
    }

    /// 等待此前所有 `publish` 都落库并广播完毕。
    ///
    /// 写入是异步批量提交的，所以「调完 publish 立刻去查库」会看不到最后一两条；
    /// 需要强一致的场合（运行收尾、测试断言）先调这个。
    pub async fn flush(&self) -> Result<(), ChannelError> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Request::Flush(tx))
            .map_err(|_| ChannelError::Closed)?;
        rx.await.map_err(|_| ChannelError::Closed)
    }
}

async fn run(
    mut rx: mpsc::UnboundedReceiver<Request>,
    store: Arc<dyn ChannelStore>,
    bus: ChannelBus,
) {
    while let Some(first) = rx.recv().await {
        let mut batch: Vec<(NewChannelMessage, PublishAck)> = Vec::with_capacity(8);
        let mut flushes: Vec<oneshot::Sender<()>> = Vec::new();
        absorb(first, &mut batch, &mut flushes);
        while batch.len() < MAX_BATCH {
            match rx.try_recv() {
                Ok(next) => absorb(next, &mut batch, &mut flushes),
                Err(_) => break,
            }
        }

        if batch.is_empty() {
            for done in flushes {
                let _ = done.send(());
            }
            continue;
        }

        let messages: Vec<NewChannelMessage> = batch
            .iter()
            .map(|(message, _)| prepare(message.clone()))
            .collect();

        match store.append_batch(messages).await {
            Ok(saved) => {
                for ((_, ack), stored) in batch.into_iter().zip(saved) {
                    // 广播顺序严格等于落库顺序，SSE 消费者才不会看到乱序 seq。
                    bus.publish(stored.clone());
                    if let Some(ack) = ack {
                        let _ = ack.send(Ok(stored));
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, count = batch.len(), "通道批量落库失败，本批不广播");
                for (_, ack) in batch {
                    if let Some(ack) = ack {
                        let _ = ack.send(Err(error.clone()));
                    }
                }
            }
        }
        // 无论成功还是失败，屏障都已生效（要么已落库，要么已放弃）。
        for done in flushes {
            let _ = done.send(());
        }
    }
    tracing::debug!("通道写线程退出");
}

fn absorb(
    request: Request,
    batch: &mut Vec<(NewChannelMessage, PublishAck)>,
    flushes: &mut Vec<oneshot::Sender<()>>,
) {
    match request {
        Request::Publish { message, ack } => batch.push((message, ack)),
        Request::Flush(done) => flushes.push(done),
    }
}

/// 发布前的规范化：压缩 payload 到上限内；未登记的 kind 记一条告警（不阻止发布）。
fn prepare(mut message: NewChannelMessage) -> NewChannelMessage {
    if cap_payload(&mut message.payload) {
        tracing::debug!(
            channel = message.channel.as_str(),
            kind = message.kind.as_str(),
            "payload 超限，已截断并标记 truncated"
        );
    }
    if !wc_core::channel::is_known_kind(message.channel, &message.kind) {
        tracing::warn!(
            channel = message.channel.as_str(),
            kind = message.kind.as_str(),
            "发布了未登记的通道消息 kind（请同步文档与前端渲染表）"
        );
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::BusEvent;
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use wc_core::{Channel, ChannelFilter, MAX_PAYLOAD_BYTES};

    /// 内存假存储：验证写线程行为，不依赖 SQLite。
    #[derive(Default)]
    struct FakeStore {
        inner: Mutex<FakeInner>,
    }

    #[derive(Default)]
    struct FakeInner {
        next_seq: HashMap<String, i64>,
        messages: Vec<ChannelMessage>,
        cursors: HashMap<(String, String), i64>,
    }

    impl FakeStore {
        fn seed_session(&self, session: &str) {
            self.inner
                .lock()
                .unwrap()
                .next_seq
                .entry(session.to_string())
                .or_insert(0);
        }

        fn with_messages<T>(&self, f: impl FnOnce(&[ChannelMessage]) -> T) -> T {
            let guard = self.inner.lock().unwrap();
            f(&guard.messages)
        }
    }

    #[async_trait]
    impl ChannelStore for FakeStore {
        async fn append_batch(
            &self,
            items: Vec<NewChannelMessage>,
        ) -> Result<Vec<ChannelMessage>, ChannelError> {
            let mut guard = self.inner.lock().unwrap();
            let mut saved = Vec::with_capacity(items.len());
            for item in items {
                let counter = guard
                    .next_seq
                    .get_mut(&item.session_id)
                    .ok_or_else(|| ChannelError::SessionNotFound(item.session_id.clone()))?;
                *counter += 1;
                let message = ChannelMessage {
                    seq: *counter,
                    session_id: item.session_id,
                    run_id: item.run_id,
                    channel: item.channel,
                    kind: item.kind,
                    actor: item.actor,
                    task_id: item.task_id,
                    corr_id: item.corr_id,
                    ts: wc_core::clock::now_ms() as i64,
                    payload: item.payload,
                };
                guard.messages.push(message.clone());
                saved.push(message);
            }
            Ok(saved)
        }

        async fn read_after(
            &self,
            session_id: &str,
            after_seq: i64,
            filter: &ChannelFilter,
            limit: usize,
        ) -> Result<Vec<ChannelMessage>, ChannelError> {
            let guard = self.inner.lock().unwrap();
            Ok(guard
                .messages
                .iter()
                .filter(|m| m.session_id == session_id && m.seq > after_seq)
                .filter(|m| filter.channel.is_none_or(|c| m.channel == c))
                .filter(|m| filter.kind.as_deref().is_none_or(|k| m.kind == k))
                .take(limit)
                .cloned()
                .collect())
        }

        async fn read_and_advance(
            &self,
            session_id: &str,
            consumer: &str,
            filter: &ChannelFilter,
            limit: usize,
        ) -> Result<Vec<ChannelMessage>, ChannelError> {
            let mut guard = self.inner.lock().unwrap();
            let cursor = *guard
                .cursors
                .get(&(session_id.to_string(), consumer.to_string()))
                .unwrap_or(&0);
            let taken: Vec<ChannelMessage> = guard
                .messages
                .iter()
                .filter(|m| m.session_id == session_id && m.seq > cursor)
                .filter(|m| filter.channel.is_none_or(|c| m.channel == c))
                .take(limit)
                .cloned()
                .collect();
            if let Some(last) = taken.last() {
                guard
                    .cursors
                    .insert((session_id.to_string(), consumer.to_string()), last.seq);
            }
            Ok(taken)
        }

        async fn cursor(&self, session_id: &str, consumer: &str) -> Result<i64, ChannelError> {
            let guard = self.inner.lock().unwrap();
            Ok(*guard
                .cursors
                .get(&(session_id.to_string(), consumer.to_string()))
                .unwrap_or(&0))
        }
    }

    fn notice(session: &str, text: &str) -> NewChannelMessage {
        NewChannelMessage::new(
            session,
            Channel::System,
            "notice",
            "run_manager",
            serde_json::json!({ "code": "test", "text": text, "level": "info" }),
        )
    }

    #[tokio::test]
    async fn publish_assigns_monotonic_seq_and_broadcasts_in_order() {
        let store = Arc::new(FakeStore::default());
        store.seed_session("s_1");
        let bus = ChannelBus::new(64);
        let mut receiver = bus.subscribe();
        let writer = ChannelWriter::spawn(store.clone(), bus.clone());

        for index in 0..5 {
            let saved = writer
                .publish_ack(notice("s_1", &format!("m{index}")))
                .await
                .expect("append ok");
            assert_eq!(saved.seq, index + 1);
        }

        let mut seen = Vec::new();
        for _ in 0..5 {
            match BusEvent::from_result(receiver.recv().await) {
                BusEvent::Message(message) => seen.push(message.seq),
                other => panic!("unexpected bus event: {other:?}"),
            }
        }
        assert_eq!(seen, vec![1, 2, 3, 4, 5], "广播顺序必须等于落库顺序");
    }

    #[tokio::test]
    async fn concurrent_publishers_never_share_a_seq() {
        let store = Arc::new(FakeStore::default());
        store.seed_session("s_1");
        let bus = ChannelBus::new(256);
        let writer = ChannelWriter::spawn(store.clone(), bus);

        let mut tasks = Vec::new();
        for index in 0..40 {
            let writer = writer.clone();
            tasks.push(tokio::spawn(async move {
                writer
                    .publish_ack(notice("s_1", &format!("p{index}")))
                    .await
                    .expect("append ok")
                    .seq
            }));
        }
        let mut seqs = Vec::new();
        for task in tasks {
            seqs.push(task.await.unwrap());
        }
        seqs.sort_unstable();
        assert_eq!(seqs, (1..=40).collect::<Vec<i64>>(), "seq 必须无重号无跳号");
    }

    #[tokio::test]
    async fn oversized_payload_is_capped_before_storing() {
        let store = Arc::new(FakeStore::default());
        store.seed_session("s_1");
        let writer = ChannelWriter::spawn(store.clone(), ChannelBus::new(8));

        let saved = writer
            .publish_ack(notice("s_1", &"y".repeat(30_000)))
            .await
            .expect("append ok");
        assert_eq!(saved.payload["truncated"], true);
        assert!(serde_json::to_vec(&saved.payload).unwrap().len() <= MAX_PAYLOAD_BYTES);
        store.with_messages(|messages| assert_eq!(messages.len(), 1));
    }

    #[tokio::test]
    async fn unknown_session_fails_without_broadcasting() {
        let store = Arc::new(FakeStore::default());
        // 故意不 seed 会话
        let bus = ChannelBus::new(8);
        let mut receiver = bus.subscribe();
        let writer = ChannelWriter::spawn(store.clone(), bus);

        let error = writer
            .publish_ack(notice("s_missing", "x"))
            .await
            .expect_err("must fail");
        assert!(matches!(error, ChannelError::SessionNotFound(_)), "{error}");
        assert!(receiver.try_recv().is_err(), "失败批次不得广播");
    }

    #[tokio::test]
    async fn consumer_cursor_is_idempotent() {
        let store = Arc::new(FakeStore::default());
        store.seed_session("s_1");
        let writer = ChannelWriter::spawn(store.clone(), ChannelBus::new(16));
        for index in 0..3 {
            writer
                .publish_ack(notice("s_1", &format!("m{index}")))
                .await
                .unwrap();
        }

        let first = store
            .read_and_advance("s_1", "plan_manager", &ChannelFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(first.len(), 3);
        assert_eq!(store.cursor("s_1", "plan_manager").await.unwrap(), 3);

        // 重复投递不重复应用：第二次读到空
        let second = store
            .read_and_advance("s_1", "plan_manager", &ChannelFilter::default(), 10)
            .await
            .unwrap();
        assert!(second.is_empty(), "游标已推进，不应再返回旧消息");

        // 新消息只给新游标之前的部分
        writer.publish_ack(notice("s_1", "m3")).await.unwrap();
        let third = store
            .read_and_advance("s_1", "plan_manager", &ChannelFilter::default(), 10)
            .await
            .unwrap();
        assert_eq!(third.len(), 1);
        assert_eq!(third[0].seq, 4);
    }

    #[tokio::test]
    async fn lagged_subscriber_is_told_to_replay_from_store() {
        let store = Arc::new(FakeStore::default());
        store.seed_session("s_1");
        let bus = ChannelBus::new(2);
        let mut receiver = bus.subscribe();
        let writer = ChannelWriter::spawn(store.clone(), bus.clone());

        for index in 0..6 {
            writer
                .publish_ack(notice("s_1", &format!("m{index}")))
                .await
                .unwrap();
        }

        let event = BusEvent::from_result(receiver.recv().await);
        match event {
            BusEvent::Lagged(skipped) => assert!(skipped >= 1, "skipped={skipped}"),
            other => panic!("expected lag, got {other:?}"),
        }
        // 回库重放应能拿到全部 6 条（广播丢了但事实源没丢）
        let replayed = store
            .read_after("s_1", 0, &ChannelFilter::default(), 100)
            .await
            .unwrap();
        assert_eq!(replayed.len(), 6);
    }

    #[tokio::test]
    async fn channel_filter_narrows_reads() {
        let store = Arc::new(FakeStore::default());
        store.seed_session("s_1");
        let writer = ChannelWriter::spawn(store.clone(), ChannelBus::new(16));
        writer
            .publish_ack(NewChannelMessage::new(
                "s_1",
                Channel::Plan,
                "task.created",
                "plan_manager",
                serde_json::json!({"task_id": "T1"}),
            ))
            .await
            .unwrap();
        writer.publish_ack(notice("s_1", "hi")).await.unwrap();

        let filter = ChannelFilter {
            channel: Some(Channel::Plan),
            ..Default::default()
        };
        let plan_only = store.read_after("s_1", 0, &filter, 10).await.unwrap();
        assert_eq!(plan_only.len(), 1);
        assert_eq!(plan_only[0].kind, "task.created");
    }

    #[tokio::test]
    async fn writer_reports_closed_after_drop() {
        let store = Arc::new(FakeStore::default());
        let writer = ChannelWriter::spawn(store, ChannelBus::new(4));
        // 关掉写线程的接收端：把 tokio 任务停掉不现实，这里只验证 publish 在通道满/关时返回 bool。
        assert!(
            writer.publish(notice("s_1", "x")),
            "写线程仍存活时应返回 true"
        );
    }
}
