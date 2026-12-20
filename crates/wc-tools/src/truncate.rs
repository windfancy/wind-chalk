//! 工具输出截断（沿用 wind-pi `tools/truncate.rs` 的口径：2000 行 / 50 KiB）。
//!
//! 超限时保留「头 + 尾」并插入一行说明，让模型知道被截断了、该用 `read` 分段看。

/// 单次进 transcript 的最大行数。
pub const DEFAULT_MAX_LINES: usize = 2000;
/// 单次进 transcript 的最大字节数。
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;

/// 截断结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Truncated {
    pub text: String,
    pub truncated: bool,
}

/// 按行数 / 字节数双阈值截断；未超限时原样返回。
pub fn truncate_for_model(text: &str) -> Truncated {
    truncate_with_limits(text, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES)
}

/// 可指定阈值的版本（测试与后续配置项用）。
pub fn truncate_with_limits(text: &str, max_lines: usize, max_bytes: usize) -> Truncated {
    let line_count = text.lines().count();
    if line_count <= max_lines && text.len() <= max_bytes {
        return Truncated {
            text: text.to_string(),
            truncated: false,
        };
    }

    let head_lines = (max_lines * 6 / 10).max(1);
    let tail_lines = (max_lines * 3 / 10).max(1);
    let head: Vec<&str> = text.lines().take(head_lines).collect();
    let tail: Vec<&str> = {
        let mut collected: Vec<&str> = text.lines().rev().take(tail_lines).collect();
        collected.reverse();
        collected
    };

    let mut head_text = head.join("\n");
    if head_text.len() > max_bytes * 6 / 10 {
        head_text = truncate_to_bytes(&head_text, max_bytes * 6 / 10);
    }
    let mut tail_text = tail.join("\n");
    if tail_text.len() > max_bytes * 3 / 10 {
        tail_text = truncate_to_bytes_tail(&tail_text, max_bytes * 3 / 10);
    }

    let marker = format!(
        "\n…（输出已截断：原文 {line_count} 行 / {bytes} 字节，仅保留头尾；需要中间部分请用 read 按 offset/limit 分段查看）…\n",
        bytes = text.len()
    );
    Truncated {
        text: format!("{head_text}{marker}{tail_text}"),
        truncated: true,
    }
}

fn truncate_to_bytes(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn truncate_to_bytes_tail(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut start = text.len() - limit;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &text[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_output_passes_through() {
        let result = truncate_for_model("hello\nworld");
        assert!(!result.truncated);
        assert_eq!(result.text, "hello\nworld");
    }

    #[test]
    fn too_many_lines_keeps_head_and_tail_with_marker() {
        let text: String = (1..=5000)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = truncate_for_model(&text);
        assert!(result.truncated);
        assert!(result.text.contains("line 1\n"), "头部应保留");
        assert!(result.text.contains("line 5000"), "尾部应保留");
        assert!(!result.text.contains("line 2500"), "中间应被裁掉");
        assert!(result.text.contains("已截断"));
        assert!(
            result.text.lines().count() < 2100,
            "截断后行数 {}",
            result.text.lines().count()
        );
    }

    #[test]
    fn byte_limit_triggers_even_with_few_lines() {
        let text = "x".repeat(DEFAULT_MAX_BYTES + 1000);
        let result = truncate_for_model(&text);
        assert!(result.truncated);
        assert!(result.text.len() < DEFAULT_MAX_BYTES + 2000);
    }

    #[test]
    fn multibyte_text_is_not_split_mid_character() {
        let text: String = "汉".repeat(40_000);
        let result = truncate_with_limits(&text, 10, 4096);
        assert!(result.truncated);
        // 能成功构造 String 就说明没切坏 UTF-8；再验一次字符数。
        assert!(result.text.chars().count() < 5000);
    }

    #[test]
    fn exactly_at_limits_is_not_truncated() {
        let text: String = (1..=DEFAULT_MAX_LINES)
            .map(|_| "a")
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!truncate_for_model(&text).truncated);
    }
}
