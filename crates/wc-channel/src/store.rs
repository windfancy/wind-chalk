//! 通道的持久化接口（由 `wc-store` 注入实现）。

use async_trait::async_trait;

use wc_core::{ChannelFilter, ChannelMessage, NewChannelMessage};

/// 通道层错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelError {
    /// `sessions` 里没有这个会话（取号失败）。
    SessionNotFound(String),
    /// 存储层失败（信息已脱敏，仅用于日志/诊断）。
    Store(String),
    /// 写线程已关闭（进程正在退出）。
    Closed,
    /// `payload` 超过上限且无法压缩（正常路径不该出现，因为写入方会先 `cap_payload`）。
    PayloadTooLarge(usize),
}

impl std::fmt::Display for ChannelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SessionNotFound(session) => write!(f, "会话不存在: {session}"),
            Self::Store(detail) => write!(f, "通道存储失败: {detail}"),
            Self::Closed => write!(f, "通道写线程已关闭"),
            Self::PayloadTooLarge(bytes) => write!(f, "payload 过大: {bytes} 字节"),
        }
    }
}

impl std::error::Error for ChannelError {}

/// 通道的持久化契约。
///
/// 两条硬约束（§3.5）：
/// 1. `append_batch` 必须在**单个事务**里为一个会话取号并落库，`seq` 严格单调递增；
/// 2. `read_and_advance` 的读取与游标推进必须在**同一事务**内完成，重复调用不重复返回。
#[async_trait]
pub trait ChannelStore: Send + Sync + 'static {
    /// 批量追加（`seq` 由存储层分配）。返回顺序与入参一致。
    async fn append_batch(
        &self,
        items: Vec<NewChannelMessage>,
    ) -> Result<Vec<ChannelMessage>, ChannelError>;

    /// 读取 `seq > after_seq` 的消息（按 `seq` 升序）。
    async fn read_after(
        &self,
        session_id: &str,
        after_seq: i64,
        filter: &ChannelFilter,
        limit: usize,
    ) -> Result<Vec<ChannelMessage>, ChannelError>;

    /// 读取该消费者游标之后的消息，并把游标推进到本次读到的最新 `seq`。
    async fn read_and_advance(
        &self,
        session_id: &str,
        consumer: &str,
        filter: &ChannelFilter,
        limit: usize,
    ) -> Result<Vec<ChannelMessage>, ChannelError>;

    /// 读取某消费者的当前游标（未消费过返回 0）。
    async fn cursor(&self, session_id: &str, consumer: &str) -> Result<i64, ChannelError>;
}
