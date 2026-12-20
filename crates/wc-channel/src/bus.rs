//! 进程内广播：只是低延迟通知，**不是**事实源。
//!
//! 订阅者遇到 `Lagged` 时不要在内存里补，而是按自己游标回库重放（§3.5）。

use tokio::sync::broadcast;

use wc_core::ChannelMessage;

/// 默认广播缓冲（条）。按会话共享一个总线，容量按「最活跃会话的消息速率」估算。
pub const DEFAULT_BUS_CAPACITY: usize = 1024;

/// 订阅端收到的三种情况。
#[derive(Debug, Clone)]
pub enum BusEvent {
    /// 新消息。
    Message(ChannelMessage),
    /// 落后了 `skipped` 条：调用方应按游标回库重放。
    Lagged(u64),
    /// 总线已关闭。
    Closed,
}

/// 进程内广播总线（可克隆，克隆共享同一底层 channel）。
#[derive(Clone)]
pub struct ChannelBus {
    sender: broadcast::Sender<ChannelMessage>,
}

impl ChannelBus {
    /// 新建总线（`capacity` 为环形缓冲条数，至少 1）。
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity.max(1));
        Self { sender }
    }

    /// 订阅。
    pub fn subscribe(&self) -> broadcast::Receiver<ChannelMessage> {
        self.sender.subscribe()
    }

    /// 发布一条已落库的消息；没人订阅时不算错误。
    pub fn publish(&self, message: ChannelMessage) {
        let _ = self.sender.send(message);
    }

    /// 当前订阅者数量（用于 SSE 连接上限与诊断）。
    pub fn subscriber_count(&self) -> usize {
        self.sender.receiver_count()
    }
}

impl BusEvent {
    /// 把 `broadcast::Receiver::recv` 的结果映射成总线事件。
    pub fn from_result(result: Result<ChannelMessage, broadcast::error::RecvError>) -> BusEvent {
        match result {
            Ok(message) => BusEvent::Message(message),
            Err(broadcast::error::RecvError::Lagged(skipped)) => BusEvent::Lagged(skipped),
            Err(broadcast::error::RecvError::Closed) => BusEvent::Closed,
        }
    }
}
