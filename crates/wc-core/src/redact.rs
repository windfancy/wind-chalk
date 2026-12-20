//! 密钥/凭据脱敏（§9.3）。
//!
//! 零依赖实现：按「关键字 + 分隔符」和已知厂商前缀扫描，把敏感片段替换为 `***`。
//! 目的是挡住「日志/错误信息/导出包里意外带出密钥」这一类问题，不追求加密强度。

const SECRET_MARKERS: &[&str] = &[
    "bearer ",
    "authorization:",
    "authorization=",
    "x-api-key",
    "api_key",
    "api-key",
    "apikey",
    "access_token",
    "refresh_token",
    "token=",
    "password",
    "cookie:",
    "set-cookie",
];

const SECRET_PREFIXES: &[&str] = &["sk-", "sk_", "ghp_", "xoxb-", "AKIA"];

/// 把文本里看起来像凭据的片段替换成 `***`。
///
/// 规则：
/// - `<关键字><分隔符><值>` → 值被替换（保留关键字与分隔符，便于排障）；
/// - 独立出现的已知前缀 `sk-…` / `ghp_…` / `AKIA…` → 整段替换。
pub fn scrub_secrets(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&scrub_line(line));
    }
    out
}

fn scrub_line(line: &str) -> String {
    let scrubbed = scrub_markers(line);
    scrub_prefixes(&scrubbed)
}

/// 认证方案词（`Bearer` 等）：其后紧跟的才是秘密，不要把方案词本身抹掉。
fn is_auth_scheme(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "bearer" | "basic" | "token" | "digest" | "negotiate"
    )
}

/// 对每个「关键字 + 分隔符」把后面的取值抹掉，直到下一个空白/引号/逗号。
fn scrub_markers(line: &str) -> String {
    let mut result = line.to_string();
    let mut search_from = 0usize;
    loop {
        // 每次重算小写副本：上一次替换会改变长度，不能拿旧下标继续。
        let lowered = result.to_ascii_lowercase();
        if search_from >= lowered.len() {
            break;
        }
        let Some((marker, marker_at)) = find_next_marker(&lowered, search_from) else {
            break;
        };
        let after_marker = marker_at + marker.len();
        let Some(value_offset) = value_start(&result[after_marker..]) else {
            search_from = after_marker;
            continue;
        };
        let value_start_at = after_marker + value_offset;
        let value_len = value_len(&result[value_start_at..]);
        if value_len == 0 {
            search_from = value_start_at;
            continue;
        }
        let value = &result[value_start_at..value_start_at + value_len];
        if is_auth_scheme(value) {
            // 跳过方案词，让 `bearer <token>` 这类标记接着抹真正的秘密。
            search_from = value_start_at + value_len;
            continue;
        }
        result.replace_range(value_start_at..value_start_at + value_len, "***");
        search_from = value_start_at + 3;
    }
    result
}

fn find_next_marker(lowered: &str, from: usize) -> Option<(&'static str, usize)> {
    let mut best: Option<(&'static str, usize)> = None;
    for marker in SECRET_MARKERS {
        if let Some(offset) = lowered[from..].find(marker) {
            let at = from + offset;
            if best.is_none_or(|(_, best_at)| at < best_at) {
                best = Some((marker, at));
            }
        }
    }
    best
}

/// 关键字之后要求的分隔符（`:`、`=`、空白），返回取值的起始偏移。
fn value_start(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'"' | b'\'') {
        index += 1;
    }
    match bytes.get(index) {
        Some(b':') | Some(b'=') => index += 1,
        // 标记本身已带分隔符（如 `token=`、`bearer `）时直接取值。
        _ if index > 0 => return Some(index),
        _ => return None,
    }
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'"' | b'\'') {
        index += 1;
    }
    Some(index)
}

fn value_len(rest: &str) -> usize {
    rest.char_indices()
        .find(|(_, ch)| {
            matches!(
                ch,
                ' ' | '\t' | ',' | ';' | '"' | '\'' | ')' | '}' | ']' | '\r'
            ) || *ch == '\n'
        })
        .map(|(index, _)| index)
        .unwrap_or(rest.len())
}

/// 已知前缀的裸 token（哪怕没有关键字也要抹掉）。
fn scrub_prefixes(line: &str) -> String {
    let mut result = String::with_capacity(line.len());
    let mut rest = line;
    while !rest.is_empty() {
        let mut earliest: Option<(usize, &'static str)> = None;
        for prefix in SECRET_PREFIXES {
            if let Some(at) = rest.find(prefix) {
                // 前缀必须出现在词首（避免误伤 `task-…` 这类普通单词）。
                let at_boundary = at == 0
                    || !rest[..at]
                        .chars()
                        .next_back()
                        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
                if at_boundary && earliest.is_none_or(|(best, _)| at < best) {
                    earliest = Some((at, prefix));
                }
            }
        }
        match earliest {
            Some((at, prefix)) => {
                result.push_str(&rest[..at]);
                result.push_str("***");
                let after = &rest[at + prefix.len()..];
                let keep = value_len(after);
                rest = &after[keep..];
            }
            None => {
                result.push_str(rest);
                break;
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_tokens_are_scrubbed() {
        let scrubbed = scrub_secrets("Authorization: Bearer sk-live-1234567890abcdef");
        assert!(!scrubbed.contains("1234567890abcdef"), "{scrubbed}");
        assert!(scrubbed.contains("***"), "{scrubbed}");
        assert!(scrubbed.starts_with("Authorization: Bearer"), "{scrubbed}");
    }

    #[test]
    fn key_value_pairs_are_scrubbed_and_structure_survives() {
        let scrubbed = scrub_secrets(r#"{"api_key":"sk-abc123","model":"deepseek-v4"}"#);
        assert!(!scrubbed.contains("sk-abc123"), "{scrubbed}");
        assert!(scrubbed.contains("\"model\":\"deepseek-v4\""), "{scrubbed}");
        assert!(scrubbed.contains("***"), "{scrubbed}");
    }

    #[test]
    fn bare_prefixed_tokens_are_scrubbed() {
        let scrubbed = scrub_secrets("upstream rejected ghp_ABCDEF0123456789 for repo x");
        assert!(!scrubbed.contains("ghp_ABCDEF0123456789"), "{scrubbed}");
        assert!(scrubbed.contains("for repo x"), "{scrubbed}");
    }

    #[test]
    fn ordinary_text_survives_untouched() {
        let text = "cargo test ok (12 passed); files: crates/wc-core/src/lib.rs";
        assert_eq!(scrub_secrets(text), text);
        // 类似但非密钥的普通词（`task-…`）不应被误伤。
        let text = "task-completed in 3ms, disk-usage 40%";
        assert_eq!(scrub_secrets(text), text);
    }

    #[test]
    fn multiline_keeps_line_count() {
        let text = "line one\napi_key=sk-xyz999\nline three";
        let scrubbed = scrub_secrets(text);
        assert_eq!(scrubbed.lines().count(), 3);
        assert!(!scrubbed.contains("sk-xyz999"), "{scrubbed}");
        assert!(scrubbed.contains("line three"));
    }

    #[test]
    fn empty_input_is_empty() {
        assert_eq!(scrub_secrets(""), "");
    }
}
