//! 密钥/凭据脱敏（§9.3）。
//!
//! 零依赖实现：按「关键字 + 分隔符」和已知厂商前缀扫描，把敏感片段替换为 `***`。
//! 目的是挡住「日志/错误信息/导出包里意外带出密钥」这一类问题，不追求加密强度。

const SECRET_MARKERS: &[&str] = &[
    "bearer ",
    "basic ",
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

const SECRET_PREFIXES: &[&str] = &[
    "sk-", "sk_", "ghp_", "gho_", "github_pat_", "glpat-", "xoxb-", "xoxp-", "AKIA",
];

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
    let scrubbed = scrub_scheme_tokens(&scrubbed);
    let scrubbed = scrub_prefixes(&scrubbed);
    scrub_jwts(&scrubbed)
}

/// 认证方案词（`Bearer` 等）：其后紧跟的才是秘密，不要把方案词本身抹掉。
fn is_auth_scheme(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "bearer" | "basic" | "token" | "digest" | "negotiate"
    )
}

/// 跳过空白取下一个 token 的起止（返回 `(start, len)` 相对原串偏移）。
fn next_token(rest: &str) -> Option<(usize, usize)> {
    let bytes = rest.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'"' | b'\'') {
        index += 1;
    }
    if index >= bytes.len() {
        return None;
    }
    let len = value_len(&rest[index..]);
    if len == 0 { None } else { Some((index, len)) }
}

/// 对每个「关键字 + 分隔符」把后面的取值抹掉，直到下一个空白/引号/逗号。
///
/// 取值是认证方案词（`Bearer`/`Basic` 等）时，**原子消费**「方案词 + 紧随其后的 token」：
/// 只抹方案词后面的真正凭据，并跳过已处理片段，不依赖后续 marker 再次命中。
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
            // `Bearer <secret>`：方案词保留，抹掉紧跟的凭据 token。
            let after_scheme = value_start_at + value_len;
            if let Some((token_offset, token_len)) = next_token(&result[after_scheme..]) {
                let token_at = after_scheme + token_offset;
                result.replace_range(token_at..token_at + token_len, "***");
                search_from = token_at + 3;
            } else {
                search_from = after_scheme;
            }
            continue;
        }
        result.replace_range(value_start_at..value_start_at + value_len, "***");
        search_from = value_start_at + 3;
    }
    result
}

/// 兜底扫描独立出现的 `bearer <token>` / `basic <token>` 片段（大小写不敏感）。
fn scrub_scheme_tokens(line: &str) -> String {
    let mut result = line.to_string();
    let mut from = 0usize;
    loop {
        let lowered = result.to_ascii_lowercase();
        if from >= lowered.len() {
            break;
        }
        let mut hit: Option<usize> = None;
        for scheme in ["bearer ", "basic "] {
            if let Some(offset) = lowered[from..].find(scheme) {
                let at = from + offset;
                let boundary = at == 0
                    || !result[..at]
                        .chars()
                        .next_back()
                        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
                if boundary && hit.is_none_or(|best| at < best) {
                    hit = Some(at);
                }
            }
        }
        let Some(at) = hit else { break };
        let scheme_len = if lowered[at..].starts_with("bearer ") { 7 } else { 6 };
        let after = at + scheme_len;
        match next_token(&result[after..]) {
            Some((offset, len)) => {
                let token_at = after + offset;
                if &result[token_at..token_at + len] == "***" {
                    from = token_at + len;
                    continue;
                }
                result.replace_range(token_at..token_at + len, "***");
                from = token_at + 3;
            }
            None => from = after,
        }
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

/// JWT 三段式（`eyJ...\.eyJ...`）裸 token：无论有没有关键字都抹掉。
fn scrub_jwts(line: &str) -> String {
    let mut result = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("eyJ") {
        let at_boundary = at == 0
            || !rest[..at]
                .chars()
                .next_back()
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
        if !at_boundary {
            result.push_str(&rest[..at + 3]);
            rest = &rest[at + 3..];
            continue;
        }
        let len = rest[at..]
            .char_indices()
            .find(|(_, ch)| !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.')))
            .map(|(index, _)| index)
            .unwrap_or(rest.len() - at);
        let token = &rest[at..at + len];
        if token.matches('.').count() >= 2 && token.len() >= 24 {
            result.push_str(&rest[..at]);
            result.push_str("***");
            rest = &rest[at + len..];
        } else {
            result.push_str(&rest[..at + 3]);
            rest = &rest[at + 3..];
        }
    }
    result.push_str(rest);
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

    #[test]
    fn bearer_and_basic_tokens_scrubbed_even_without_known_prefix() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
        let scrubbed = scrub_secrets(&format!("Authorization: Bearer {jwt}"));
        assert!(!scrubbed.contains(jwt), "{scrubbed}");
        assert!(!scrubbed.contains("eyJhbGci"), "{scrubbed}");
        assert!(scrubbed.starts_with("Authorization: Bearer"), "{scrubbed}");

        let scrubbed = scrub_secrets("Authorization: Basic dXNlcjpwYXNzd29yZA==");
        assert!(!scrubbed.contains("dXNlcjpwYXNzd29yZA"), "{scrubbed}");

        let scrubbed = scrub_secrets("authorization: bearer tok_12345");
        assert!(!scrubbed.contains("tok_12345"), "{scrubbed}");

        let scrubbed = scrub_secrets(r#"{"authorization":"Bearer tok_abc"}"#);
        assert!(!scrubbed.contains("tok_abc"), "{scrubbed}");

        let scrubbed = scrub_secrets("Authorization: Bearer gho_abcdefghijklmnop");
        assert!(!scrubbed.contains("gho_abcdefghijklmnop"), "{scrubbed}");
    }

    #[test]
    fn consecutive_scheme_headers_scrub_both() {
        let text = "Authorization: Bearer tok_one\nProxy: Basic dXNlcjpwYXNz\nX-API-Key: plain-secret-value";
        let scrubbed = scrub_secrets(text);
        assert!(!scrubbed.contains("tok_one"), "{scrubbed}");
        assert!(!scrubbed.contains("dXNlcjpwYXNz"), "{scrubbed}");
        assert!(!scrubbed.contains("plain-secret-value"), "{scrubbed}");
    }
}
