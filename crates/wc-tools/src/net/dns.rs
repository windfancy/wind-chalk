//! 自研 DNS 查询（UDP + TCP 回退，无第三方 DNS 库）。
//!
//! 支持 A / AAAA / CNAME / MX / NS / TXT / SOA；含压缩指针循环保护与标签边界检查。

use std::collections::HashSet;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio_util::sync::CancellationToken;

pub const QTYPE_MAP: &[(&str, u16)] = &[
    ("A", 1),
    ("NS", 2),
    ("CNAME", 5),
    ("SOA", 6),
    ("MX", 15),
    ("TXT", 16),
    ("AAAA", 28),
];

pub fn qtype_code(name: &str) -> Option<u16> {
    QTYPE_MAP
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, code)| *code)
}

pub fn qtype_name(code: u16) -> &'static str {
    match code {
        1 => "A",
        2 => "NS",
        5 => "CNAME",
        6 => "SOA",
        15 => "MX",
        16 => "TXT",
        28 => "AAAA",
        252 => "AXFR",
        _ => "UNKNOWN",
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DnsRecord {
    pub name: String,
    pub rtype: String,
    pub ttl: u32,
    pub value: String,
}

fn encode_name(name: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(format!("DNS 标签非法: {label}"));
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    Ok(out)
}

fn decode_name(packet: &[u8], offset: usize) -> Result<(String, usize), String> {
    let mut labels = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    let mut cursor = offset;
    let mut next = None;
    let mut jumped = false;
    loop {
        if cursor >= packet.len() {
            return Err("DNS 域名越界".into());
        }
        if !seen.insert(cursor) {
            return Err("DNS 压缩指针循环".into());
        }
        let len = packet[cursor];
        if len == 0 {
            cursor += 1;
            break;
        }
        if len & 0xC0 == 0xC0 {
            if cursor + 1 >= packet.len() {
                return Err("DNS 压缩指针截断".into());
            }
            let pointer = (((len & 0x3F) as usize) << 8) | packet[cursor + 1] as usize;
            if !jumped {
                next = Some(cursor + 2);
                jumped = true;
            }
            cursor = pointer;
            continue;
        }
        if len > 63 || cursor + 1 + len as usize > packet.len() {
            return Err("DNS 标签越界".into());
        }
        labels.push(
            String::from_utf8_lossy(&packet[cursor + 1..cursor + 1 + len as usize]).to_string(),
        );
        cursor += 1 + len as usize;
    }
    Ok((labels.join("."), next.unwrap_or(cursor)))
}

fn decode_rdata(rtype: u16, rdata: &[u8], packet: &[u8], rdata_offset: usize) -> String {
    match rtype {
        1 if rdata.len() == 4 => rdata
            .iter()
            .map(|b| b.to_string())
            .collect::<Vec<_>>()
            .join("."),
        28 if rdata.len() == 16 => {
            let groups: Vec<String> = rdata
                .chunks(2)
                .map(|pair| format!("{:02x}{:02x}", pair[0], pair[1]))
                .collect();
            groups.join(":")
        }
        5 | 2 => decode_name(packet, rdata_offset)
            .map(|(name, _)| name)
            .unwrap_or_default(),
        15 if rdata.len() >= 3 => {
            let pref = u16::from_be_bytes([rdata[0], rdata[1]]);
            let exchange = decode_name(packet, rdata_offset + 2)
                .map(|(name, _)| name)
                .unwrap_or_default();
            format!("{pref} {exchange}")
        }
        16 => {
            let mut texts = Vec::new();
            let mut i = 0;
            while i < rdata.len() {
                let len = rdata[i] as usize;
                i += 1;
                if i + len > rdata.len() {
                    break;
                }
                texts.push(String::from_utf8_lossy(&rdata[i..i + len]).to_string());
                i += len;
            }
            texts.join(" ")
        }
        6 => {
            let _ = (rdata, packet);
            "SOA".to_string()
        }
        _ => format!("<{} bytes>", rdata.len()),
    }
}

fn build_query(name: &str, qtype: u16, id: u16) -> Result<Vec<u8>, String> {
    let mut packet = Vec::new();
    packet.extend_from_slice(&id.to_be_bytes());
    packet.extend_from_slice(&0x0100u16.to_be_bytes()); // RD=1
    packet.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    packet.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT
    packet.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    packet.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    packet.extend_from_slice(&encode_name(name)?);
    packet.extend_from_slice(&qtype.to_be_bytes());
    packet.extend_from_slice(&1u16.to_be_bytes()); // IN
    Ok(packet)
}

fn parse_response(packet: &[u8], name: &str, qtype: u16) -> Result<Vec<DnsRecord>, String> {
    parse_records(packet, name, qtype, false)
}

fn parse_records(
    packet: &[u8],
    name: &str,
    qtype: u16,
    all_types: bool,
) -> Result<Vec<DnsRecord>, String> {
    if packet.len() < 12 {
        return Err("DNS 响应截断".into());
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    let rcode = flags & 0x0F;
    if rcode != 0 {
        return Err(format!("DNS 返回错误码 rcode={rcode}"));
    }
    let qd = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let an = u16::from_be_bytes([packet[6], packet[7]]) as usize;
    let mut offset = 12;
    for _ in 0..qd {
        let (_, next) = decode_name(packet, offset)?;
        offset = next + 4;
        if offset > packet.len() {
            return Err("DNS Question 越界".into());
        }
    }
    let mut records = Vec::new();
    for _ in 0..an {
        let (rr_name, mut cursor) = decode_name(packet, offset)?;
        if cursor + 10 > packet.len() {
            return Err("DNS RR 头部越界".into());
        }
        let rtype = u16::from_be_bytes([packet[cursor], packet[cursor + 1]]);
        let ttl = u32::from_be_bytes([
            packet[cursor + 4],
            packet[cursor + 5],
            packet[cursor + 6],
            packet[cursor + 7],
        ]);
        let rdlen = u16::from_be_bytes([packet[cursor + 8], packet[cursor + 9]]) as usize;
        cursor += 10;
        if cursor + rdlen > packet.len() {
            return Err("DNS RDATA 越界".into());
        }
        let rdata = &packet[cursor..cursor + rdlen];
        let value = decode_rdata(rtype, rdata, packet, cursor);
        if !value.is_empty()
            && (all_types || qtype == 255 || rtype == qtype || rtype == 5 || rtype == 2)
        {
            records.push(DnsRecord {
                name: if rr_name.is_empty() {
                    name.to_string()
                } else {
                    rr_name
                },
                rtype: qtype_name(rtype).to_string(),
                ttl,
                value,
            });
        }
        cursor += rdlen;
        offset = cursor;
    }
    Ok(records)
}

async fn exchange_udp(
    resolver: &str,
    query: &[u8],
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, String> {
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|error| format!("UDP 绑定失败: {error}"))?;
    socket
        .connect(resolver)
        .await
        .map_err(|error| format!("连接 DNS 服务器失败: {error}"))?;
    tokio::select! {
        _ = cancel.cancelled() => Err("DNS 查询已取消".into()),
        result = async {
            socket.send(query).await.map_err(|error| format!("DNS 发送失败: {error}"))?;
            let mut buf = vec![0u8; 4096];
            let size = tokio::time::timeout(timeout, socket.recv(&mut buf))
                .await
                .map_err(|_| "DNS 查询超时".to_string())?
                .map_err(|error| format!("DNS 接收失败: {error}"))?;
            buf.truncate(size);
            Ok(buf)
        } => result,
    }
}

async fn exchange_tcp(
    resolver: &str,
    query: &[u8],
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, String> {
    let mut stream = tokio::select! {
        _ = cancel.cancelled() => return Err("DNS 查询已取消".into()),
        result = tokio::time::timeout(timeout, TcpStream::connect(resolver)) =>
            result.map_err(|_| "DNS TCP 超时".to_string())?
                .map_err(|error| format!("DNS TCP 连接失败: {error}"))?,
    };
    let len = (query.len() as u16).to_be_bytes();
    let mut framed = Vec::with_capacity(query.len() + 2);
    framed.extend_from_slice(&len);
    framed.extend_from_slice(query);
    tokio::select! {
        _ = cancel.cancelled() => Err("DNS 查询已取消".into()),
        result = async {
            stream.write_all(&framed).await.map_err(|error| format!("DNS TCP 写入失败: {error}"))?;
            let mut header = [0u8; 2];
            tokio::time::timeout(timeout, stream.read_exact(&mut header))
                .await
                .map_err(|_| "DNS TCP 超时".to_string())?
                .map_err(|error| format!("DNS TCP 读取失败: {error}"))?;
            let size = u16::from_be_bytes(header) as usize;
            let mut body = vec![0u8; size];
            tokio::time::timeout(timeout, stream.read_exact(&mut body))
                .await
                .map_err(|_| "DNS TCP 超时".to_string())?
                .map_err(|error| format!("DNS TCP 读取失败: {error}"))?;
            Ok(body)
        } => result,
    }
}

/// 查询指定域名与记录类型；UDP 截断（TC 位）时自动 TCP 重试。
pub async fn resolve(
    name: &str,
    qtype: u16,
    resolver: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Vec<DnsRecord>, String> {
    let id = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u16)
        .unwrap_or(1))
    .max(1);
    let query = build_query(name, qtype, id)?;
    let mut data = exchange_udp(resolver, &query, timeout, cancel).await?;
    if data.len() >= 4 && data[2] & 0x02 != 0 {
        // TC 位置位 → TCP 重试
        data = exchange_tcp(resolver, &query, timeout, cancel).await?;
    }
    parse_response(&data, name, qtype)
}

/// 尝试对 `nameserver`（`host:port`）发起 AXFR 区域传送，返回收到的全部记录。
///
/// 仅发送单条标准 AXFR 查询并读取响应；服务端拒绝（RCODE 非 0）或连接失败时返回错误。
pub async fn zone_transfer(
    domain: &str,
    nameserver: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Vec<DnsRecord>, String> {
    let id = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u16)
        .unwrap_or(1))
    .max(1);
    let mut query = build_query(domain, 252, id)?;
    query[2] = 0x00; // AXFR 不使用递归（RFC 5936）

    let mut stream = tokio::select! {
        _ = cancel.cancelled() => return Err("AXFR 已取消".into()),
        result = tokio::time::timeout(timeout, TcpStream::connect(nameserver)) =>
            result.map_err(|_| "AXFR TCP 连接超时".to_string())?
                .map_err(|error| format!("AXFR TCP 连接失败: {error}"))?,
    };
    let len = (query.len() as u16).to_be_bytes();
    let mut framed = Vec::with_capacity(query.len() + 2);
    framed.extend_from_slice(&len);
    framed.extend_from_slice(&query);
    stream
        .write_all(&framed)
        .await
        .map_err(|error| format!("AXFR TCP 写入失败: {error}"))?;
    stream
        .flush()
        .await
        .map_err(|error| format!("AXFR TCP 刷新失败: {error}"))?;

    let mut records: Vec<DnsRecord> = Vec::new();
    let mut messages = 0usize;
    let mut ended = false;
    // 整体截止时间：避免对端逐字节滴流拖住工具（每条消息单独超时不够）
    let deadline = tokio::time::Instant::now() + timeout.saturating_mul(4);
    loop {
        if messages >= 512 || records.len() >= 5000 || ended {
            break;
        }
        if cancel.is_cancelled() {
            return Err("AXFR 已取消".into());
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let mut header = [0u8; 2];
        let read = tokio::select! {
            _ = cancel.cancelled() => return Err("AXFR 已取消".into()),
            result = tokio::time::timeout(remaining, stream.read_exact(&mut header)) => result,
        };
        match read {
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break, // 对端关闭或读超时：结束读取
        }
        let size = u16::from_be_bytes(header) as usize;
        if size < 12 {
            break;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let mut body = vec![0u8; size];
        let ok = tokio::select! {
            _ = cancel.cancelled() => return Err("AXFR 已取消".into()),
            result = tokio::time::timeout(remaining, stream.read_exact(&mut body)) => result,
        };
        match ok {
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
        messages += 1;
        let rcode = body[3] & 0x0f;
        if rcode != 0 {
            return Err(format!("AXFR 被拒绝 (RCODE={rcode})"));
        }
        let batch = parse_records(&body, domain, 252, true)?;
        for record in batch {
            if record.rtype == "SOA" && !records.is_empty() {
                // 结尾 SOA：区域传送完成
                ended = true;
                break;
            }
            records.push(record);
        }
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_names_with_compression() {
        let q = build_query("a.example.com", 1, 42).unwrap();
        assert_eq!(&q[12..15], &[1, b'a', 7]);
        let (name, next) = decode_name(&q, 12).unwrap();
        assert_eq!(name, "a.example.com");
        assert_eq!(next, q.len() - 4);
        // 压缩指针：0xc0 0x0c 指向偏移 12
        let mut packet = q.clone();
        packet.extend_from_slice(&[0xc0, 0x0c]);
        let (compressed, _) = decode_name(&packet, q.len()).unwrap();
        assert_eq!(compressed, "a.example.com");
        // 自指压缩指针必须报错
        let mut bad = vec![0u8; 16];
        bad[12] = 0xc0;
        bad[13] = 12;
        assert!(decode_name(&bad, 12).is_err());
    }

    #[test]
    fn parses_a_record_response() {
        let mut packet = vec![0u8; 12];
        packet[2] = 0x81; // QR + RD
        packet[3] = 0x80; // NOERROR
        packet[5] = 1; // QD
        packet[7] = 1; // AN
        packet.extend_from_slice(&encode_name("example.com").unwrap());
        packet.extend_from_slice(&1u16.to_be_bytes());
        packet.extend_from_slice(&1u16.to_be_bytes());
        packet.extend_from_slice(&[0xc0, 0x0c]); // 压缩 name
        packet.extend_from_slice(&1u16.to_be_bytes()); // A
        packet.extend_from_slice(&1u16.to_be_bytes()); // IN
        packet.extend_from_slice(&60u32.to_be_bytes()); // TTL
        packet.extend_from_slice(&4u16.to_be_bytes()); // RDLEN
        packet.extend_from_slice(&[93, 184, 216, 34]); // 93.184.216.34
        let records = parse_response(&packet, "example.com", 1).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].value, "93.184.216.34");
        assert_eq!(records[0].ttl, 60);
    }

    #[test]
    fn qtype_lookup() {
        assert_eq!(qtype_code("A"), Some(1));
        assert_eq!(qtype_code("AAAA"), Some(28));
        assert_eq!(qtype_code("BOGUS"), None);
        assert_eq!(qtype_name(15), "MX");
    }

    #[tokio::test]
    async fn zone_transfer_stops_at_overall_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await; // 读走查询后挂住不响应
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        });
        let cancel = CancellationToken::new();
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            zone_transfer(
                "example.com",
                &addr.to_string(),
                Duration::from_millis(50),
                &cancel,
            ),
        )
        .await
        .expect("zone_transfer 应在整体截止时间内返回");
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "实际耗时 {:?}",
            started.elapsed()
        );
    }
}
