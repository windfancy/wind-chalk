//! 工具输出预消化（`digest` 角色，§4.7.2）：大输出进 transcript 前先由本地小模型压要点。
//!
//! 默认关闭（`tools.digest_enabled=false`）。开启后：
//! - 只对超过 `tools.digest_over_bytes` 的输出生效；
//! - 摘要必须保住确定性可校验的东西（如 `[exit code: N]`），校验不过就退回原文/截断；
//! - 原文照旧由调用方写证据库（M3 落地），executor 需要细节时按证据回读。

use std::sync::Arc;

use serde_json::Value;

use wc_core::roles::Role;
use wc_llm::ModelRuntime;

use crate::usage::CallStats;

/// digest 的系统提示。
pub const DIGEST_SYSTEM_PROMPT: &str = "\
你是工具输出压缩器。把给你的命令/文件输出压成不超过 8 行的要点，必须保留：
- 文件路径与行号、关键 symbol 名
- 命令与退出码（例如 [exit code: 12] 要原样保留）
- 错误信息原文的关键句
不要编造输出里没有的内容，不要复述整段日志。只输出要点文本。";

/// digest 配置（`tools.digest_*`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DigestConfig {
    pub enabled: bool,
    pub over_bytes: usize,
}

impl Default for DigestConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            over_bytes: 8192,
        }
    }
}

impl DigestConfig {
    /// 从设置快照构造。
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<Value>) -> Self {
        Self {
            enabled: wc_core::settings::bool_or(
                lookup("tools.digest_enabled").as_ref(),
                "tools.digest_enabled",
            ),
            over_bytes: wc_core::settings::int_or(
                lookup("tools.digest_over_bytes").as_ref(),
                "tools.digest_over_bytes",
            )
            .max(256) as usize,
        }
    }
}

/// digest 的结果。
#[derive(Debug, Clone)]
pub struct DigestOutcome {
    /// 要进 transcript 的文本（digest 成功时是摘要，否则是原文）。
    pub text: String,
    pub used_digest: bool,
    /// 失败/跳过原因（诊断用）。
    pub note: Option<String>,
    /// 本次 digest 过程中全部 LLM 调用的统计（含校验失败的重试，全部计入用量）。
    pub stats: Vec<CallStats>,
}

impl DigestOutcome {
    fn untouched(text: &str, note: Option<&str>) -> Self {
        Self {
            text: text.to_string(),
            used_digest: false,
            note: note.map(str::to_string),
            stats: Vec::new(),
        }
    }
}

/// 视配置决定是否压缩一段工具输出。
pub async fn maybe_digest(
    runtime: Option<&Arc<ModelRuntime>>,
    config: &DigestConfig,
    original: &str,
    input_chars: usize,
) -> DigestOutcome {
    if !config.enabled {
        return DigestOutcome::untouched(original, Some("disabled"));
    }
    if original.len() <= config.over_bytes {
        return DigestOutcome::untouched(original, Some("below_threshold"));
    }
    let Some(runtime) = runtime else {
        return DigestOutcome::untouched(original, Some("no_runtime"));
    };
    if !runtime.has_role(Role::Digest) {
        return DigestOutcome::untouched(original, Some("digest_role_unbound"));
    }

    // 送 digest 模型的输入先截断到设置预算（默认 24000 字符），避免上下文溢出。
    let budget = input_chars.max(1_000);
    let mut input: String = original.chars().take(budget).collect();
    if original.chars().count() > budget {
        input.push_str("\n…（输入过长已截断）");
    }
    let messages = vec![
        wc_llm::ChatMessage::system(DIGEST_SYSTEM_PROMPT),
        wc_llm::ChatMessage::user(format!(
            "工具输出（{} 字节，送入 {} 字符）：\n\n{}",
            original.len(),
            input.chars().count(),
            input
        )),
    ];

    let mut last_note = "empty_digest";
    let mut stats: Vec<CallStats> = Vec::new();
    for _attempt in 0..2 {
        match runtime
            .complete_text(Role::Digest, messages.clone(), Some(2048))
            .await
        {
            Ok((text, meta)) => {
                // 每次成功返回的模型调用（包括随后校验失败的尝试）都计入用量。
                stats.push(CallStats::from_meta(&meta));
                let text = text.trim().to_string();
                match validate_digest(original, &text) {
                    Ok(()) => {
                        return DigestOutcome {
                            text,
                            used_digest: true,
                            note: None,
                            stats,
                        };
                    }
                    Err(reason) => last_note = reason,
                }
            }
            Err(error) => {
                tracing::warn!(%error, "digest 调用失败，退回原文");
                let mut outcome = DigestOutcome::untouched(original, Some("digest_call_failed"));
                outcome.stats = stats;
                return outcome;
            }
        }
    }
    let mut outcome = DigestOutcome::untouched(original, Some(last_note));
    outcome.stats = stats;
    outcome
}

/// 确定性校验：摘要必须非空、更短，且保住「退出码」这类硬信息。
pub fn validate_digest(original: &str, digest: &str) -> Result<(), &'static str> {
    if digest.trim().is_empty() {
        return Err("empty_digest");
    }
    if digest.len() >= original.len() {
        return Err("digest_not_shorter");
    }
    if let Some(code) = extract_exit_code(original)
        && !digest.contains(&code)
    {
        return Err("exit_code_lost");
    }
    Ok(())
}

/// 从输出里抽 `[exit code: N]` 片段。
pub fn extract_exit_code(text: &str) -> Option<String> {
    let start = text.find("[exit code:")?;
    let end = text[start..].find(']')?;
    Some(text[start..start + end + 1].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wc_core::profile::{Caps, ModelProfile, Protocol};
    use wc_core::roles::RoleBinding;
    use wc_llm::{FakeProvider, FakeReply, ProfileHandle};

    fn runtime_with_digest(replies: Vec<FakeReply>) -> Arc<ModelRuntime> {
        let provider = Arc::new(FakeProvider::new("digest-model", replies));
        let profile = ModelProfile {
            id: 1,
            name: "digest".into(),
            protocol: Protocol::OpenAi,
            preset: Some("llama_cpp".into()),
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "digest-model".into(),
            api_key_env: None,
            has_key: false,
            context_window: Some(32_000),
            model_max_context: Some(32_000),
            max_output: None,
            temperature: None,
            thinking: None,
            params: serde_json::json!({}),
            timeouts: None,
            concurrency: None,
            caps: Caps::default(),
            pricing: None,
            enabled: true,
        };
        Arc::new(ModelRuntime::new(
            vec![ProfileHandle::new(profile, provider)],
            vec![RoleBinding {
                role: Role::Digest,
                profile: "digest".into(),
                temperature: None,
                max_output: None,
                thinking: None,
                fallbacks: vec![],
            }],
            None,
        ))
    }

    #[tokio::test]
    async fn disabled_by_default_passes_output_through() {
        let long = "x".repeat(20_000);
        let outcome = maybe_digest(None, &DigestConfig::default(), &long, 24_000).await;
        assert!(!outcome.used_digest);
        assert_eq!(outcome.text.len(), long.len());
        assert_eq!(outcome.note.as_deref(), Some("disabled"));
    }

    #[tokio::test]
    async fn small_outputs_are_not_digested() {
        let runtime = runtime_with_digest(vec![FakeReply::text("should not be used")]);
        let config = DigestConfig {
            enabled: true,
            over_bytes: 1000,
        };
        let outcome = maybe_digest(Some(&runtime), &config, "short output", 24_000).await;
        assert!(!outcome.used_digest);
        assert_eq!(outcome.text, "short output");
        assert_eq!(outcome.note.as_deref(), Some("below_threshold"));
    }

    #[tokio::test]
    async fn large_output_is_digested_when_role_is_bound() {
        let original = format!(
            "{}\n[exit code: 3]",
            (0..400)
                .map(|index| format!("src/main.rs:{index}: something happened"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let runtime = runtime_with_digest(vec![FakeReply::text(
            "要点：src/main.rs 大量重复输出\n[exit code: 3] 失败",
        )]);
        let config = DigestConfig {
            enabled: true,
            over_bytes: 1000,
        };
        let outcome = maybe_digest(Some(&runtime), &config, &original, 24_000).await;
        assert!(outcome.used_digest, "{:?}", outcome.note);
        assert!(outcome.text.len() < original.len());
        assert!(outcome.text.contains("[exit code: 3]"));
        let stats = outcome.stats.last().cloned().expect("应有统计");
        assert_eq!(stats.role, Role::Digest);
        assert!(stats.is_local);
    }

    #[tokio::test]
    async fn digest_losing_exit_code_is_rejected_and_falls_back() {
        let original = format!("{}\n[exit code: 7]", "y".repeat(4000));
        let runtime = runtime_with_digest(vec![
            FakeReply::text("忽略了退出码的摘要"),
            FakeReply::text("还是忽略了退出码"),
        ]);
        let config = DigestConfig {
            enabled: true,
            over_bytes: 1000,
        };
        let outcome = maybe_digest(Some(&runtime), &config, &original, 24_000).await;
        assert!(!outcome.used_digest, "校验不过应退回原文");
        assert_eq!(outcome.text, original);
        assert_eq!(outcome.note.as_deref(), Some("exit_code_lost"));
    }

    #[tokio::test]
    async fn missing_digest_role_falls_back_to_original() {
        let provider = Arc::new(FakeProvider::new("exec-model", vec![]));
        let profile = ModelProfile {
            id: 1,
            name: "exec".into(),
            protocol: Protocol::OpenAi,
            preset: None,
            base_url: "https://api.example.com/v1".into(),
            model: "exec-model".into(),
            api_key_env: None,
            has_key: true,
            context_window: Some(128_000),
            model_max_context: Some(128_000),
            max_output: None,
            temperature: None,
            thinking: None,
            params: serde_json::json!({}),
            timeouts: None,
            concurrency: None,
            caps: Caps::default(),
            enabled: true,
            pricing: None,
        };
        let runtime = Arc::new(ModelRuntime::new(
            vec![ProfileHandle::new(profile, provider)],
            vec![RoleBinding {
                role: Role::Executor,
                profile: "exec".into(),
                temperature: None,
                max_output: None,
                thinking: None,
                fallbacks: vec![],
            }],
            Some("exec".into()),
        ));
        let config = DigestConfig {
            enabled: true,
            over_bytes: 100,
        };
        let outcome = maybe_digest(Some(&runtime), &config, &"z".repeat(500), 24_000).await;
        assert!(!outcome.used_digest);
        // digest 未绑定 → 回落时注意：角色解析会落到 executor（§4.2 的降级口径），
        // 所以这里只断言「没把原文弄丢」。
        assert!(!outcome.text.is_empty());
    }

    #[test]
    fn config_reads_from_settings_registry_defaults() {
        let config = DigestConfig::from_lookup(|_| None);
        assert!(!config.enabled);
        assert_eq!(config.over_bytes, 8192);
        let config = DigestConfig::from_lookup(|key| match key {
            "tools.digest_enabled" => Some(serde_json::json!(true)),
            "tools.digest_over_bytes" => Some(serde_json::json!(1024)),
            _ => None,
        });
        assert!(config.enabled);
        assert_eq!(config.over_bytes, 1024);
    }

    #[test]
    fn exit_code_extraction() {
        assert_eq!(
            extract_exit_code("boom\n[exit code: 12]").as_deref(),
            Some("[exit code: 12]")
        );
        assert_eq!(extract_exit_code("no code here"), None);
    }
}
