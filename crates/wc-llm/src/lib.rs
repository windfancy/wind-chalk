//! `wc-llm`：模型 Provider 与运行时。
//!
//! M1 范围（§10）：OpenAI 兼容协议（含本地 llama.cpp / Ollama / vLLM 的 `/v1` 端点）——
//! SSE 解析、流式工具调用拼接、重试与超时、`Provider` trait、本地 profile 路径与能力校验。
//! Anthropic / Google / Bedrock 与 `ModelRuntime` 的角色解析、降级链、`complete_json` 在 M2。

pub mod anthropic;
pub mod bedrock;
pub mod catalog;
pub mod error;
pub mod fake;
pub mod google;
pub mod http;
pub mod openai;
pub mod recorder;
pub mod runtime;
pub mod sse;
pub mod types;

pub use error::LlmError;
pub use fake::{FakeProvider, FakeReply};
pub use openai::OpenAiProvider;
pub use recorder::{LlmRecord, LlmRecorder};
pub use runtime::{
    CallMeta, ModelRuntime, ProfileHandle, RoleStream, TestReport, build_provider,
    recording_provider, test_connectivity,
};
pub use types::{
    AssistantEvent, ChatMessage, ChatRequest, Provider, ProviderStream, Role, ToolCall,
    ToolCallAccumulator, ToolSpec, Usage,
};
