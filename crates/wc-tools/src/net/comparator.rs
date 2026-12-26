//! 响应差分比较器（算法移植自 `cli-sqlmap/src/detect/comparator.rs`，纯自研简化实现）。
//!
//! 先做动态内容清洗（时间戳 / nonce / 随机 ID / 数字），再按行与 token 计算相似度，
//! 供 `request_replay`、`authz_diff`、`param_fuzz`、`xss_probe` 等共用。

use regex::Regex;
use std::collections::BTreeSet;
use std::sync::OnceLock;

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiffResult {
    pub equal: bool,
    pub similarity: f64,
    pub baseline_lines: usize,
    pub candidate_lines: usize,
    pub added_lines: Vec<String>,
    pub removed_lines: Vec<String>,
}

fn dynamic_regexes() -> &'static [Regex] {
    static REGEXES: OnceLock<Vec<Regex>> = OnceLock::new();
    REGEXES.get_or_init(|| {
        [
            r"(?i)(csrf|token|nonce|session|sid|timestamp|ts|nonce)=[a-zA-Z0-9_\-./+=]{6,}",
            r"\b[0-9a-fA-F]{16,}\b",
            r#"\b\d{4}[-/]\d{2}[-/]\d{2}[T ]\d{2}:\d{2}:\d{2}[^\s<"']*"#,
            r"\b\d{10,13}\b",
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).expect("valid dynamic regex"))
        .collect()
    })
}

/// 清洗动态内容与 HTML 注释，保留结构性文本。
pub fn normalize(input: &str) -> String {
    let comment = Regex::new(r"(?s)<!--.*?-->").expect("valid comment regex");
    let mut text = comment.replace_all(input, "").to_string();
    for regex in dynamic_regexes() {
        text = regex.replace_all(&text, "{DYN}").to_string();
    }
    // 仅替换同时含字母与数字的随机串，避免误伤普通英文词。
    let random = Regex::new(r"\b[a-zA-Z0-9_-]{12,}\b").expect("valid random regex");
    text = random
        .replace_all(&text, |caps: &regex::Captures| {
            let matched = &caps[0];
            if matched.bytes().any(|b| b.is_ascii_digit())
                && matched.bytes().any(|b| b.is_ascii_alphabetic())
            {
                "{DYN}".to_string()
            } else {
                matched.to_string()
            }
        })
        .to_string();
    text.lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn tokens(text: &str) -> BTreeSet<String> {
    text.split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|token| !token.is_empty())
        .map(|token| token.to_ascii_lowercase())
        .collect()
}

/// 比较基线与候选响应。
pub fn compare(baseline: &str, candidate: &str) -> DiffResult {
    let left = normalize(baseline);
    let right = normalize(candidate);
    let left_lines: Vec<&str> = left.lines().collect();
    let right_lines: Vec<&str> = right.lines().collect();
    let left_set: BTreeSet<String> = left_lines.iter().map(|line| line.to_string()).collect();
    let right_set: BTreeSet<String> = right_lines.iter().map(|line| line.to_string()).collect();
    let added_lines: Vec<String> = right_lines
        .iter()
        .filter(|line| !left_set.contains(**line))
        .take(20)
        .map(|line| line.chars().take(300).collect())
        .collect();
    let removed_lines: Vec<String> = left_lines
        .iter()
        .filter(|line| !right_set.contains(**line))
        .take(20)
        .map(|line| line.chars().take(300).collect())
        .collect();

    let a = tokens(&left);
    let b = tokens(&right);
    let intersection = a.intersection(&b).count();
    let union = a.union(&b).count();
    let jaccard = if union == 0 {
        1.0
    } else {
        intersection as f64 / union as f64
    };
    let common_lines = left_lines
        .iter()
        .filter(|line| right_set.contains(**line))
        .count();
    let line_ratio = if left_lines.is_empty() && right_lines.is_empty() {
        1.0
    } else {
        common_lines as f64 / left_lines.len().max(right_lines.len()).max(1) as f64
    };
    DiffResult {
        equal: left == right,
        similarity: (jaccard * 0.6 + line_ratio * 0.4).clamp(0.0, 1.0),
        baseline_lines: left_lines.len(),
        candidate_lines: right_lines.len(),
        added_lines,
        removed_lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_dynamic_tokens_and_detects_real_diff() {
        let base = "<html><body>id=nonce=abcdef123456\n<span>ts=1700000000123</span>\nWelcome</body></html>";
        let same =
            "<html><body>id=nonce=zzzz999888\n<span>ts=1700000000999</span>\nWelcome</body></html>";
        let changed = "<html><body>id=nonce=abcdef123456\n<span>ts=1700000000123</span>\nAdmin panel</body></html>";
        assert!(compare(base, same).equal);
        let diff = compare(base, changed);
        assert!(!diff.equal);
        assert!(diff.similarity < 0.95);
        assert!(!diff.added_lines.is_empty());
    }
}
