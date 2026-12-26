//! `wc-core`：领域类型与纯逻辑数据。
//!
//! 约束（由 `tests/architecture.rs` 固化）：不依赖网络、数据库、agent、server，
//! 也不做文件 IO。这里只放「值得被所有层共用、且不引入任何基础设施」的东西。

pub mod channel;
pub mod clock;
pub mod config;
pub mod error;
pub mod ids;
pub mod net;
pub mod profile;
pub mod redact;
pub mod roles;
pub mod settings;

pub use channel::{
    Channel, ChannelFilter, ChannelMessage, KNOWN_KINDS, MAX_PAYLOAD_BYTES, NewChannelMessage,
    cap_payload,
};
pub use error::{ApiError, ErrorCode, Result};
pub use profile::{Caps, ModelProfile, Protocol, Timeouts};
pub use roles::{Role, RoleBinding, RoleChain, RoleTarget};
