//! 时间戳：库内统一 RFC3339 UTC 毫秒；信封里的 `ts` 用毫秒整数。

use time::format_description::FormatItem;
use time::macros::format_description;
use time::{OffsetDateTime, UtcOffset};

const RFC3339_MILLIS: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z");

/// 当前 Unix 毫秒时间戳。
pub fn now_ms() -> u64 {
    let now = OffsetDateTime::now_utc();
    (now.unix_timestamp_nanos() / 1_000_000) as u64
}

/// 当前时间的 RFC3339 UTC 毫秒字符串，例如 `2026-12-20T09:46:18.123Z`。
pub fn now_rfc3339() -> String {
    format_ms(now_ms())
}

/// 会话产物目录时间戳（本地时间 `YYYYMMDD-HHMMSS`；本地偏移不可得时用 UTC）。
pub fn directory_timestamp(rfc3339: &str) -> Option<String> {
    let parsed =
        OffsetDateTime::parse(rfc3339.trim(), &time::format_description::well_known::Rfc3339)
            .ok()?;
    let offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    parsed
        .to_offset(offset)
        .format(format_description!(
            "[year][month][day]-[hour][minute][second]"
        ))
        .ok()
}

/// 本地时区的 `YYYY-MM-DD`（记忆日摘要按用户本地日期归档，避免 UTC 零点错位）。
pub fn local_day_string() -> String {
    let offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    OffsetDateTime::now_utc()
        .to_offset(offset)
        .format(format_description!("[year]-[month]-[day]"))
        .unwrap_or_else(|_| format_ms(now_ms())[..10].to_string())
}

/// 把 Unix 毫秒格式化为 RFC3339 UTC 毫秒字符串。
pub fn format_ms(ms: u64) -> String {
    let seconds = (ms / 1000) as i64;
    let nanos = ((ms % 1000) * 1_000_000) as i32;
    let stamp = OffsetDateTime::from_unix_timestamp(seconds)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
        .replace_nanosecond(nanos as u32)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
        .to_offset(UtcOffset::UTC);
    stamp
        .format(RFC3339_MILLIS)
        .unwrap_or_else(|_| "1970-01-01T00:00:00.000Z".to_string())
}

/// 把 RFC3339 UTC 毫秒字符串解析回 Unix 毫秒（与 [`format_ms`] 互逆）。
pub fn parse_rfc3339_ms(text: &str) -> Option<u64> {
    let parsed =
        OffsetDateTime::parse(text.trim(), &time::format_description::well_known::Rfc3339).ok()?;
    let millis = parsed.unix_timestamp_nanos() / 1_000_000;
    u64::try_from(millis).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_round_trips() {
        let ms = 1_766_220_000_123u64;
        assert_eq!(parse_rfc3339_ms(&format_ms(ms)), Some(ms));
        assert_eq!(parse_rfc3339_ms("2025-12-20T08:40:00.123Z"), Some(ms));
        assert_eq!(parse_rfc3339_ms("not a timestamp"), None);
    }

    #[test]
    fn formats_utc_with_millis_and_z() {
        let text = format_ms(1_766_220_000_123);
        assert_eq!(text, "2025-12-20T08:40:00.123Z");
        assert!(text.ends_with('Z'));
        assert_eq!(text.len(), 24);
    }

    #[test]
    fn now_looks_like_rfc3339() {
        let text = now_rfc3339();
        assert_eq!(text.len(), 24, "{text}");
        assert!(text.contains('T') && text.ends_with('Z'), "{text}");
    }
}
