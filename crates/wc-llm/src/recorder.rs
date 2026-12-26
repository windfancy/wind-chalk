//! 模型调用记录器：运行时在每次 Provider 调用结束（成功/失败）时回调宿主。

use serde_json::Value;

/// 一次模型调用的记录（响应与请求都已组装成可落库的形态）。
#[derive(Debug, Clone)]
pub struct LlmRecord {
    /// 角色（`executor` / `planner` / `approver` / `memory` / ...）。
    pub role: String,
    pub profile: String,
    pub model: String,
    /// 请求快照：model / messages / tools / 采样参数。
    pub request: Value,
    pub response_text: String,
    /// 工具调用 JSON 数组（无调用为 `[]`）。
    pub tool_calls: Value,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub duration_ms: u64,
    /// `ok` / `error`。
    pub status: String,
    pub error: Option<String>,
}

/// 记录器句柄（由宿主实现落库/脱敏/裁剪）。
pub trait LlmRecorder: Send + Sync {
    /// 运行时在 run 启动后登记当前 run 上下文（`session_id` 在创建记录器时确定）。
    fn set_run(&self, _run_id: Option<&str>, _subagent_id: Option<&str>) {}

    /// 一次 Provider 调用结束。
    fn record(&self, record: LlmRecord);
}
