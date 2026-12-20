//! 模型目录与版本化价格表（§4.6）。
//!
//! 内置一份小表：认出常见模型的窗口 / 输出上限 / 能力 / 价格。价格是**示例值**
//! （币种 USD，按 1M token 计），用于用量面板的成本估算；未知模型返回 `None`，
//! 用量里 `cost_usd` 就记 `NULL`（UI 显示「未定价」而不是 0）。

use serde::{Deserialize, Serialize};

use wc_core::profile::{CacheMode, Caps};

use crate::types::Usage;

/// 目录/价格表版本（写进 `usage_ledger.price_version`）。
pub const CATALOG_VERSION: &str = "2026-12-01";

/// 未知模型的默认窗口（§4.6）。
pub const DEFAULT_CONTEXT_WINDOW: u32 = 32_000;

/// 价格（USD / 1M token）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Price {
    pub input_per_million: f64,
    pub output_per_million: f64,
    pub cache_read_per_million: f64,
}

/// 目录条目。
#[derive(Debug, Clone, Copy)]
pub struct ModelEntry {
    /// 规范 id（前缀匹配它，因此带日期后缀的版本也能认出）。
    pub id: &'static str,
    /// 额外别名（同样前缀匹配）。
    pub aliases: &'static [&'static str],
    pub context_window: u32,
    pub max_output: u32,
    pub tools: bool,
    pub json_schema: bool,
    pub vision: bool,
    /// `Some("none")` = 明确不支持 thinking。
    pub thinking: Option<&'static str>,
    pub cache: CacheMode,
    pub price: Option<Price>,
}

/// 内置目录（顺序即匹配优先级）。
const ENTRIES: &[ModelEntry] = &[
    ModelEntry {
        id: "deepseek-chat",
        aliases: &["deepseek-v3"],
        context_window: 131_072,
        max_output: 8_192,
        tools: true,
        json_schema: true,
        vision: false,
        thinking: None,
        cache: CacheMode::Automatic,
        price: Some(Price {
            input_per_million: 0.27,
            output_per_million: 1.10,
            cache_read_per_million: 0.07,
        }),
    },
    ModelEntry {
        id: "deepseek-reasoner",
        aliases: &["deepseek-r1"],
        context_window: 131_072,
        max_output: 16_384,
        tools: true,
        json_schema: true,
        vision: false,
        thinking: None,
        cache: CacheMode::Automatic,
        price: Some(Price {
            input_per_million: 0.55,
            output_per_million: 2.19,
            cache_read_per_million: 0.14,
        }),
    },
    ModelEntry {
        id: "gpt-4.1",
        aliases: &["gpt-4o"],
        context_window: 1_047_576,
        max_output: 32_768,
        tools: true,
        json_schema: true,
        vision: true,
        thinking: Some("medium"),
        cache: CacheMode::Automatic,
        price: Some(Price {
            input_per_million: 2.00,
            output_per_million: 8.00,
            cache_read_per_million: 0.50,
        }),
    },
    ModelEntry {
        id: "claude-sonnet-4",
        aliases: &["claude-3-7-sonnet"],
        context_window: 200_000,
        max_output: 64_000,
        tools: true,
        json_schema: false,
        vision: true,
        thinking: Some("high"),
        cache: CacheMode::Explicit,
        price: Some(Price {
            input_per_million: 3.00,
            output_per_million: 15.00,
            cache_read_per_million: 0.30,
        }),
    },
    ModelEntry {
        id: "claude-opus-4",
        aliases: &[],
        context_window: 200_000,
        max_output: 32_000,
        tools: true,
        json_schema: false,
        vision: true,
        thinking: Some("high"),
        cache: CacheMode::Explicit,
        price: Some(Price {
            input_per_million: 15.00,
            output_per_million: 75.00,
            cache_read_per_million: 1.50,
        }),
    },
    ModelEntry {
        id: "gemini-2.5-pro",
        aliases: &[],
        context_window: 1_048_576,
        max_output: 65_536,
        tools: true,
        json_schema: true,
        vision: true,
        thinking: Some("high"),
        cache: CacheMode::Automatic,
        price: Some(Price {
            input_per_million: 1.25,
            output_per_million: 10.00,
            cache_read_per_million: 0.31,
        }),
    },
    ModelEntry {
        id: "gemini-2.5-flash",
        aliases: &[],
        context_window: 1_048_576,
        max_output: 65_536,
        tools: true,
        json_schema: true,
        vision: true,
        thinking: Some("low"),
        cache: CacheMode::Automatic,
        price: Some(Price {
            input_per_million: 0.30,
            output_per_million: 2.50,
            cache_read_per_million: 0.075,
        }),
    },
    ModelEntry {
        id: "qwen3-coder",
        aliases: &["qwen2.5-coder"],
        context_window: 262_144,
        max_output: 65_536,
        tools: true,
        json_schema: true,
        vision: false,
        thinking: Some("none"),
        cache: CacheMode::Automatic,
        price: None,
    },
];

/// 按模型 id 查目录（先精确，再前缀；大小写不敏感）。
pub fn lookup(model: &str) -> Option<&'static ModelEntry> {
    let needle = model.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    let matches = |entry_id: &str, entry_aliases: &[&str]| -> bool {
        let candidates = std::iter::once(entry_id).chain(entry_aliases.iter().copied());
        candidates
            .into_iter()
            .any(|candidate| needle == candidate || needle.starts_with(candidate))
    };
    ENTRIES
        .iter()
        .find(|entry| matches(entry.id, entry.aliases))
}

/// 目录条目 → 能力矩阵。
pub fn caps_of(entry: &ModelEntry) -> Caps {
    Caps {
        tools: entry.tools,
        parallel_tools: entry.tools,
        json_mode: entry.json_schema,
        json_schema: entry.json_schema,
        vision: entry.vision,
        thinking: entry.thinking.map(str::to_string),
        cache: entry.cache,
    }
}

/// 估算一次调用的成本（USD）；未定价模型返回 `None`。
pub fn estimate_cost(model: &str, usage: &Usage) -> Option<(f64, &'static str)> {
    let entry = lookup(model)?;
    let price = entry.price?;
    let per_million = 1_000_000.0;
    let cached = usage.cache_read.min(usage.input);
    let fresh_input = usage.input.saturating_sub(cached);
    let cost = (fresh_input as f64 * price.input_per_million
        + cached as f64 * price.cache_read_per_million
        + usage.output as f64 * price.output_per_million)
        / per_million;
    Some(((cost * 1_000_000.0).round() / 1_000_000.0, CATALOG_VERSION))
}

/// 未知模型时用的窗口。
pub fn default_context_window() -> u32 {
    DEFAULT_CONTEXT_WINDOW
}

/// 全部目录条目（`GET /api/catalog/models` 与设置页下拉用）。
pub fn entries() -> &'static [ModelEntry] {
    ENTRIES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_matches_exact_prefix_and_alias() {
        assert!(lookup("deepseek-chat").is_some());
        assert!(
            lookup("deepseek-chat-2026-01").is_some(),
            "带日期后缀也要认出"
        );
        assert!(lookup("deepseek-v3").is_some(), "别名应生效");
        assert!(lookup("Claude-Sonnet-4-20250514").is_some(), "大小写与前缀");
        assert!(lookup("totally-unknown-model").is_none());
        assert!(lookup("").is_none());
    }

    #[test]
    fn cost_estimation_accounts_for_cache_reads() {
        let usage = Usage {
            input: 1_000_000,
            output: 0,
            cache_read: 0,
        };
        let (cost, version) = estimate_cost("deepseek-chat", &usage).unwrap();
        assert!((cost - 0.27).abs() < 1e-6, "{cost}");
        assert_eq!(version, CATALOG_VERSION);

        // 命中缓存的部分按 cache_read 价（更便宜）
        let cached = Usage {
            input: 1_000_000,
            output: 0,
            cache_read: 1_000_000,
        };
        let (cost_cached, _) = estimate_cost("deepseek-chat", &cached).unwrap();
        assert!(cost_cached < 0.27, "缓存命中应更便宜: {cost_cached}");

        let output_only = Usage {
            input: 0,
            output: 1_000_000,
            cache_read: 0,
        };
        let (cost_out, _) = estimate_cost("deepseek-chat", &output_only).unwrap();
        assert!((cost_out - 1.10).abs() < 1e-6, "{cost_out}");
    }

    #[test]
    fn unknown_or_unpriced_models_have_no_cost() {
        assert!(estimate_cost("unknown-model", &Usage::default()).is_none());
        // qwen3-coder 在目录里但未定价 → None（不是 0）
        assert!(estimate_cost("qwen3-coder", &Usage::default()).is_none());
    }

    #[test]
    fn caps_are_derived_from_the_entry() {
        let entry = lookup("deepseek-chat").unwrap();
        let caps = caps_of(entry);
        assert!(caps.tools);
        assert!(!caps.vision);
        assert_eq!(caps.cache, CacheMode::Automatic);
        assert_eq!(entry.context_window, 131_072);
        assert!(entries().len() >= 6);
        assert_eq!(default_context_window(), 32_000);
    }
}
