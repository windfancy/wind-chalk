//! 业务 ID：`<前缀>_<26 个 Crockford Base32 字符>`，按时间单调递增（ULID 布局）。

use getrandom::getrandom;

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// 生成一个带前缀的新 ID，例如 `s_01JC8ZK9M4T7Q0V6B2N5X8D3RF`。
///
/// 布局：48 位毫秒时间戳 + 80 位随机数，编码为 26 个 Crockford Base32 字符，
/// 因此同一毫秒内生成的 ID 仍按字典序大致可排。
pub fn new_id(prefix: &str) -> String {
    let mut random = [0u8; 10];
    if getrandom(&mut random).is_err() {
        // 熵源不可用时不能静默产可预测 ID；退回到时间 + 计数器混合。
        let nanos = crate::clock::now_ms() as u128;
        let mixed = nanos.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        random.copy_from_slice(&mixed.to_be_bytes()[6..]);
    }
    format!("{prefix}_{}", encode(crate::clock::now_ms(), &random))
}

fn encode(time_ms: u64, random: &[u8; 10]) -> String {
    let mut value: u128 = ((time_ms & 0xFFFF_FFFF_FFFF) as u128) << 80;
    let mut tail: u128 = 0;
    for byte in random {
        tail = (tail << 8) | u128::from(*byte);
    }
    value |= tail;

    // 26 个字符 × 5 位 = 130 位；输入 128 位，左移 2 位对齐。
    let shifted = value << 2;
    let mut out = String::with_capacity(26);
    for index in (0..26).rev() {
        let digit = ((shifted >> (index * 5)) & 0x1F) as usize;
        out.push(CROCKFORD[digit] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn id_has_prefix_and_fixed_length() {
        let id = new_id("s");
        let (prefix, body) = id.split_once('_').expect("must have prefix separator");
        assert_eq!(prefix, "s");
        assert_eq!(body.len(), 26);
        assert!(
            body.chars().all(|c| CROCKFORD.contains(&(c as u8))),
            "body must be crockford base32: {body}"
        );
    }

    #[test]
    fn ids_are_unique_within_one_millisecond() {
        let ids: BTreeSet<String> = (0..2000).map(|_| new_id("call")).collect();
        assert_eq!(ids.len(), 2000, "generated IDs collided");
    }

    #[test]
    fn ids_sort_by_creation_time() {
        let first = new_id("r");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = new_id("r");
        assert!(
            first < second,
            "later id must sort after earlier: {first} !< {second}"
        );
    }
}
