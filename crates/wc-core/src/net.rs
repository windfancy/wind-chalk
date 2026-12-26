//! IPv4 / CIDR 纯逻辑（资产网段匹配、目标范围交集；无 IO、无外部依赖）。
//!
//! 约定：`ip` 类资产值可以是单个 IPv4 地址或 IPv4 CIDR（如 `192.168.1.0/24`）；
//! 单个地址视为 `/32`，存储时 `/32` 规范化为单个地址，网段规范化为网络地址（主机位清零）。

use std::net::Ipv4Addr;

/// 解析 IPv4 地址（严格四段十进制，不接受多余字符）。
pub fn parse_ipv4(text: &str) -> Option<Ipv4Addr> {
    text.trim().parse::<Ipv4Addr>().ok()
}

/// 前缀长度 → 32 位掩码。
pub fn mask_for(prefix: u8) -> u32 {
    match prefix {
        0 => 0,
        32.. => u32::MAX,
        value => u32::MAX << (32 - value),
    }
}

/// 解析 IPv4 或 `IPv4/prefix`（单 IP 视为 `/32`），返回 `(网络地址, 前缀长度)`。
pub fn parse_cidr(text: &str) -> Option<(Ipv4Addr, u8)> {
    let text = text.trim();
    if let Some((ip_text, prefix_text)) = text.split_once('/') {
        let ip = parse_ipv4(ip_text)?;
        let prefix: u8 = prefix_text.trim().parse().ok()?;
        if prefix > 32 {
            return None;
        }
        let base = u32::from(ip) & mask_for(prefix);
        Some((Ipv4Addr::from(base), prefix))
    } else {
        let ip = parse_ipv4(text)?;
        Some((ip, 32))
    }
}

/// 规范化 `ip` 资产的存储值：
/// - 单 IP（或 `/32`）→ `a.b.c.d`；
/// - 网段 → 网络地址 + 前缀（`192.168.1.5/24` → `192.168.1.0/24`）。
///
/// 非法值返回可读错误（`ip` 资产只接受 IPv4 单地址或 CIDR）。
pub fn normalize_ip_asset(text: &str) -> Result<String, String> {
    let trimmed = text.trim();
    let (base, prefix) = parse_cidr(trimmed).ok_or_else(|| {
        format!("IP 资产值需为 IPv4 地址或 CIDR（如 192.168.1.16 或 192.168.1.0/24）: {trimmed}")
    })?;
    if prefix == 32 {
        Ok(base.to_string())
    } else {
        Ok(format!("{base}/{prefix}"))
    }
}

/// 目标 IP 是否落在网段/地址内（`cidr` 可为单 IP 或 CIDR；解析失败返回 false）。
pub fn cidr_contains(cidr: &str, ip: &str) -> bool {
    let (Some((base, prefix)), Some(ip)) = (parse_cidr(cidr), parse_ipv4(ip)) else {
        return false;
    };
    (u32::from(ip) & mask_for(prefix)) == u32::from(base)
}

/// 两个 IPv4 地址/CIDR 是否有交集（例如单 IP 落在网段内、两个网段重叠）。
pub fn cidrs_overlap(a: &str, b: &str) -> bool {
    let (Some((base_a, prefix_a)), Some((base_b, prefix_b))) = (parse_cidr(a), parse_cidr(b)) else {
        return false;
    };
    (u32::from(base_b) & mask_for(prefix_a)) == u32::from(base_a)
        || (u32::from(base_a) & mask_for(prefix_b)) == u32::from(base_b)
}

/// 资产查询/搜索时 `ip` 资产与关键字的匹配（网段资产可被其覆盖的目标 IP 命中）：
/// - 关键字是单 IP：资产网段/地址包含该 IP（如 `192.168.1.0/24` 命中 `192.168.1.16`）；
/// - 关键字是 CIDR：资产与该网段相交（单 IP 资产落在此网段内也会命中）。
///
/// 字符串包含匹配由调用方另行处理（网段值原文无需再判）。
pub fn ip_matches_query(asset_value: &str, needle: &str) -> bool {
    if cidr_contains(asset_value, needle) {
        return true;
    }
    parse_cidr(needle).is_some() && cidrs_overlap(asset_value, needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_normalizes_ip_and_cidr() {
        assert_eq!(parse_ipv4("192.168.1.16").unwrap().to_string(), "192.168.1.16");
        assert!(parse_ipv4("192.168.1.256").is_none());
        assert!(parse_ipv4("example.com").is_none());
        assert_eq!(normalize_ip_asset(" 192.168.1.16 ").unwrap(), "192.168.1.16");
        assert_eq!(normalize_ip_asset("192.168.1.16/32").unwrap(), "192.168.1.16");
        assert_eq!(normalize_ip_asset("192.168.1.5/24").unwrap(), "192.168.1.0/24");
        assert_eq!(normalize_ip_asset("10.0.0.0/8").unwrap(), "10.0.0.0/8");
        assert!(normalize_ip_asset("192.168.1.0/33").is_err());
        assert!(normalize_ip_asset("not-an-ip").is_err());
    }

    #[test]
    fn cidr_contains_and_overlap() {
        assert!(cidr_contains("192.168.1.0/24", "192.168.1.16"));
        assert!(cidr_contains("192.168.1.0/24", "192.168.1.255"));
        assert!(!cidr_contains("192.168.1.0/24", "192.168.2.1"));
        assert!(cidr_contains("192.168.1.16", "192.168.1.16"));
        assert!(!cidr_contains("192.168.1.16", "192.168.1.17"));
        assert!(cidr_contains("192.168.1.0/25", "192.168.1.100"));
        assert!(!cidr_contains("192.168.1.0/25", "192.168.1.200"));

        assert!(cidrs_overlap("192.168.1.0/24", "192.168.1.16"));
        assert!(cidrs_overlap("192.168.1.0/24", "192.168.1.128/25"));
        assert!(cidrs_overlap("192.168.0.0/16", "192.168.1.0/24"));
        assert!(!cidrs_overlap("192.168.1.0/24", "192.168.2.0/24"));
        assert!(!cidrs_overlap("192.168.1.0/25", "192.168.1.128/25"));
    }

    #[test]
    fn search_matches_ip_targets_against_network_assets() {
        assert!(ip_matches_query("192.168.1.0/24", "192.168.1.16"));
        assert!(!ip_matches_query("192.168.1.0/24", "192.168.2.16"));
        assert!(ip_matches_query("192.168.1.16", "192.168.1.16"));
        // 反向：按网段搜索命中其内单 IP 资产
        assert!(ip_matches_query("192.168.1.16", "192.168.1.0/24"));
        assert!(!ip_matches_query("10.0.0.1", "192.168.1.0/24"));
        assert!(!ip_matches_query("192.168.1.0/24", "2088"));
    }
}
