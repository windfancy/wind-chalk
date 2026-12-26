//! `wc-server`：HTTP 服务（静态资源 + `/api/*` + SSE）。
//!
//! M0 范围（§10）：Axum 启动、中间件链、错误信封、`/api/health`、`/api/version`、
//! 占位页、`/api/sessions/{id}/events` SSE 壳。会话/模型/角色等 API 随 M1 落地。

pub mod agent_store;
pub mod api;
pub mod app;
pub mod approvals;
pub mod approver;
pub mod asset_graph;
pub mod assets;
pub mod auth;
pub mod cli_probe;
pub mod cli_tools;
pub mod config_check;
pub mod custom_tools;
pub mod error;
pub mod exploration;
pub mod llm_records;
pub mod m3;
pub mod memory;
pub mod notify;
pub mod pick;
pub mod prompts;
pub mod questions;
pub mod report_api;
pub mod routes;
pub mod state;
pub mod subagents;
pub mod tool_env;
pub mod trust;
pub mod workspaces;

pub use app::router;
pub use error::HttpError;
pub use state::AppState;
