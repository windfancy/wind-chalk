//! 瞬时增量总线（§7.3：流式增量不落库、不进通道，只走 SSE）。

use tokio::sync::broadcast;

use wc_core::clock::now_ms;

/// 默认广播缓冲。
pub const DEFAULT_DELTA_CAPACITY: usize = 1024;

/// 增量种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaKind {
    Text,
    Thinking,
}

/// 一条瞬时增量事件（对应 SSE 的 `execution.delta` 帧，无 `id`）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DeltaEvent {
    pub session_id: String,
    pub run_id: String,
    /// 第几轮（从 0 开始）；前端据此把同一轮的增量拼到一个气泡里。
    pub turn: usize,
    pub kind: DeltaKind,
    pub delta: String,
    pub ts: i64,
}

impl DeltaEvent {
    pub fn new(
        session_id: &str,
        run_id: &str,
        turn: usize,
        kind: DeltaKind,
        delta: impl Into<String>,
    ) -> Self {
        Self {
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
            turn,
            kind,
            delta: delta.into(),
            ts: now_ms() as i64,
        }
    }
}

/// 进程内增量广播（可克隆，克隆共享同一通道）。
#[derive(Clone)]
pub struct DeltaBus {
    sender: broadcast::Sender<DeltaEvent>,
}

impl DeltaBus {
    /// 新建。
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity.max(1));
        Self { sender }
    }

    /// 广播一条增量；没有订阅者时静默丢弃（增量本来就可丢，刷新后以 `messages` 为准）。
    pub fn publish(&self, event: DeltaEvent) {
        let _ = self.sender.send(event);
    }

    /// 订阅。
    pub fn subscribe(&self) -> broadcast::Receiver<DeltaEvent> {
        self.sender.subscribe()
    }

    /// 当前订阅者数量。
    pub fn subscriber_count(&self) -> usize {
        self.sender.receiver_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn publishes_to_subscribers() {
        let bus = DeltaBus::new(8);
        let mut receiver = bus.subscribe();
        bus.publish(DeltaEvent::new("s_1", "r_1", 0, DeltaKind::Text, "hi"));
        let event = receiver.recv().await.unwrap();
        assert_eq!(event.session_id, "s_1");
        assert_eq!(event.run_id, "r_1");
        assert_eq!(event.kind, DeltaKind::Text);
        assert_eq!(event.delta, "hi");
    }

    #[test]
    fn publishing_without_subscribers_is_not_an_error() {
        let bus = DeltaBus::new(4);
        bus.publish(DeltaEvent::new("s", "r", 0, DeltaKind::Thinking, "x"));
        assert_eq!(bus.subscriber_count(), 0);
    }

    #[test]
    fn delta_event_serialises_with_snake_case_kind() {
        let json =
            serde_json::to_value(DeltaEvent::new("s", "r", 2, DeltaKind::Thinking, "t")).unwrap();
        assert_eq!(json["kind"], "thinking");
        assert_eq!(json["turn"], 2);
    }
}
