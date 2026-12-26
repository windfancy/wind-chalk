//! 工具运行环境（数据/治理回调）：让 `wc-tools` 不依赖 `wc-store`/`wc-server`，
//! 由服务层注入具体实现，单测注入内存实现。

use async_trait::async_trait;
use serde_json::{Value, json};

/// 网络出站配置（从设置与会话范围派生）。
#[derive(Debug, Clone)]
pub struct NetConfig {
    pub timeout_seconds: u64,
    pub max_response_bytes: usize,
    pub proxy: Option<String>,
    pub ct_template: String,
    pub rdap_template: String,
    pub dns_resolver: String,
    /// 仅单次请求可用的选项：跳过 HTTPS 证书校验（默认 false；http_fetch 的 insecure 参数）。
    pub insecure_tls: bool,
}

impl Default for NetConfig {
    fn default() -> Self {
        let sources: Value = serde_json::from_str(
            r#"{"ct":"https://crt.sh/?q=%25.{domain}&output=json","rdap":"https://rdap.org/{kind}/{target}","dns_resolver":"1.1.1.1:53"}"#,
        )
        .unwrap_or_else(|_| json!({}));
        Self {
            timeout_seconds: 15,
            max_response_bytes: 1024 * 1024,
            proxy: None,
            ct_template: sources
                .get("ct")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            rdap_template: sources
                .get("rdap")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            dns_resolver: sources
                .get("dns_resolver")
                .and_then(Value::as_str)
                .unwrap_or("1.1.1.1:53")
                .to_string(),
            insecure_tls: false,
        }
    }
}

/// 服务层提供的工具数据/治理能力。
///
/// `invoke` 统一用 JSON 入出，避免 `wc-tools` 与 `wc-store` 类型耦合。
/// action 列表见 `wc-server/src/tool_env.rs`；未知 action 返回 `Err`。
#[async_trait]
pub trait ToolEnv: Send + Sync {
    async fn invoke(&self, action: &str, args: Value) -> Result<Value, String>;

    fn session_id(&self) -> &str {
        ""
    }

    fn target_scope_json(&self) -> Option<String> {
        None
    }

    fn net_config(&self) -> NetConfig {
        NetConfig::default()
    }
}

/// 单测用的内存环境（记录调用并返回可预置的响应）。
#[derive(Debug, Default)]
pub struct FakeToolEnv {
    pub responses: std::sync::Mutex<std::collections::BTreeMap<String, Value>>,
    pub calls: std::sync::Mutex<Vec<(String, Value)>>,
}

impl FakeToolEnv {
    pub fn with_response(mut self, action: &str, response: Value) -> Self {
        self.responses
            .get_mut()
            .unwrap()
            .insert(action.to_string(), response);
        self
    }
}

#[async_trait]
impl ToolEnv for FakeToolEnv {
    async fn invoke(&self, action: &str, args: Value) -> Result<Value, String> {
        self.calls
            .lock()
            .unwrap()
            .push((action.to_string(), args.clone()));
        Ok(self
            .responses
            .lock()
            .unwrap()
            .get(action)
            .cloned()
            .unwrap_or_else(|| json!({"ok": true, "action": action})))
    }
}
