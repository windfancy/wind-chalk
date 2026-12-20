//! `wc-channel`：共享数据通道。
//!
//! 职责边界（§3.2 / §3.5）：
//! - 定义信封的持久化接口 [`ChannelStore`]（由 `wc-store` 实现 SQLite 版本）；
//! - 唯一的取号写线程 [`ChannelWriter`]：批量落库成功后才广播；
//! - 进程内广播 [`ChannelBus`]，订阅者 lag 时一律回库重放而不是在内存里补；
//! - 消费者按游标读取并幂等推进（[`ChannelStore::read_and_advance`]）。
//!
//! 不在这里做的事：不连数据库、不认识 agent/server、不做业务判断。

pub mod bus;
pub mod store;
pub mod writer;

pub use bus::{BusEvent, ChannelBus, DEFAULT_BUS_CAPACITY};
pub use store::{ChannelError, ChannelStore};
pub use writer::ChannelWriter;

pub use wc_core::{Channel, ChannelFilter, ChannelMessage, NewChannelMessage, cap_payload};
