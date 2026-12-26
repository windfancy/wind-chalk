//! 自研 TLS 证书探测与最小 X.509 DER 解析（无第三方 TLS/X509 解析库）。
//!
//! 发送 TLS ClientHello（含 SNI），读取 ServerHello 与 Certificate 记录，
//! 提取证书链、Subject/Issuer、有效期、SAN、签名算法与 SHA-256 指纹。

use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, serde::Serialize)]
pub struct CertInfo {
    pub serial: String,
    pub subject: String,
    pub issuer: String,
    pub not_before: String,
    pub not_after: String,
    pub signature_algorithm: String,
    pub sans: Vec<String>,
    pub sha256: String,
    pub bytes: usize,
}

fn u16_be(value: u16) -> [u8; 2] {
    value.to_be_bytes()
}

fn u24_be(value: usize) -> [u8; 3] {
    [
        ((value >> 16) & 0xFF) as u8,
        ((value >> 8) & 0xFF) as u8,
        (value & 0xFF) as u8,
    ]
}

fn build_client_hello(host: &str) -> Result<Vec<u8>, String> {
    let host_bytes = host.as_bytes();
    if host_bytes.is_empty() || host_bytes.len() > 255 {
        return Err("SNI 主机名非法".into());
    }
    let mut extensions = Vec::new();
    // SNI：RFC 6066 只允许域名（IP 字面量不发 SNI，部分服务端收到 IP SNI 会直接 unrecognized_name alert）。
    if host.parse::<std::net::IpAddr>().is_err() {
        let mut sni = Vec::new();
        sni.extend_from_slice(&[0x00]); // host_name
        sni.extend_from_slice(&u16_be(host_bytes.len() as u16));
        sni.extend_from_slice(host_bytes);
        let mut sni_ext = Vec::new();
        sni_ext.extend_from_slice(&u16_be(sni.len() as u16));
        sni_ext.extend_from_slice(&sni);
        extensions.extend_from_slice(&u16_be(0x0000)); // server_name
        extensions.extend_from_slice(&u16_be(sni_ext.len() as u16));
        extensions.extend_from_slice(&sni_ext);
    }
    // supported_groups（0x000a）：ECDHE 套件必需，缺它部分服务端（OpenSSL/nginx）直接 handshake_failure。
    // 仅声明 TLS 1.2（不发 supported_versions / key_share）：TLS 1.3 的 Certificate 在加密握手中，
    // 本探针无法解密，必须让服务端回退 TLS 1.2 明文证书。
    let groups: [u16; 3] = [0x001d, 0x0017, 0x0018]; // x25519, secp256r1, secp384r1
    extensions.extend_from_slice(&u16_be(0x000a));
    extensions.extend_from_slice(&u16_be((groups.len() * 2 + 2) as u16));
    extensions.extend_from_slice(&u16_be((groups.len() * 2) as u16));
    for group in groups {
        extensions.extend_from_slice(&u16_be(group));
    }
    // ec_point_formats（0x000b）：uncompressed
    extensions.extend_from_slice(&u16_be(0x000b));
    extensions.extend_from_slice(&u16_be(2));
    extensions.push(1);
    extensions.push(0);
    // signature_algorithms
    let sigs: [u16; 6] = [0x0403, 0x0804, 0x0401, 0x0503, 0x0805, 0x0501];
    let mut sig_bytes = Vec::new();
    for sig in sigs {
        sig_bytes.extend_from_slice(&u16_be(sig));
    }
    extensions.extend_from_slice(&u16_be(0x000d));
    extensions.extend_from_slice(&u16_be((sigs.len() * 2 + 2) as u16));
    extensions.extend_from_slice(&u16_be(sig_bytes.len() as u16));
    extensions.extend_from_slice(&sig_bytes);

    // 伪随机 ClientHello random（非零；时间 + 主机字节混合即可，探针不依赖它做密钥交换）。
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15)
        ^ host_bytes
            .iter()
            .fold(0u64, |acc, byte| acc.rotate_left(5) ^ u64::from(*byte));
    let mut random = [0u8; 32];
    let mut state = seed | 1;
    for slot in &mut random {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *slot = (state & 0xFF) as u8;
    }

    let mut body = Vec::new();
    body.extend_from_slice(&[0x03, 0x03]); // legacy_version TLS 1.2
    body.extend_from_slice(&random);
    body.push(0x00); // session_id len
    // 仅 TLS 1.2 ECDHE/DHE 套件（不含 0x1301-0x1303，避免服务端误选 TLS 1.3）。
    let ciphers: [u16; 8] = [
        0xc02b, 0xc02c, 0xc02f, 0xc030, 0xcca8, 0xcca9, 0x009e, 0x009c,
    ];
    body.extend_from_slice(&u16_be((ciphers.len() * 2) as u16));
    for cipher in ciphers {
        body.extend_from_slice(&u16_be(cipher));
    }
    body.push(1); // compression_methods
    body.push(0);
    body.extend_from_slice(&u16_be(extensions.len() as u16));
    body.extend_from_slice(&extensions);

    let mut handshake = Vec::new();
    handshake.push(0x01); // ClientHello
    handshake.extend_from_slice(&u24_be(body.len()));
    handshake.extend_from_slice(&body);

    let mut record = Vec::new();
    record.push(0x16); // Handshake
    record.extend_from_slice(&[0x03, 0x03]);
    record.extend_from_slice(&u16_be(handshake.len() as u16));
    record.extend_from_slice(&handshake);
    Ok(record)
}

/// TLS alert description 名称（RFC 5246 / 8446 常见项）。
fn alert_name(description: u8) -> &'static str {
    match description {
        0 => "close_notify",
        10 => "unexpected_message",
        20 => "bad_record_mac",
        22 => "record_overflow",
        40 => "handshake_failure",
        42 => "bad_certificate",
        43 => "unsupported_certificate",
        47 => "illegal_parameter",
        50 => "decode_error",
        51 => "decrypt_error",
        70 => "protocol_version",
        71 => "insufficient_security",
        80 => "internal_error",
        86 => "inappropriate_fallback",
        109 => "missing_extension",
        112 => "unrecognized_name",
        116 => "certificate_required",
        120 => "no_application_protocol",
        _ => "unknown_alert",
    }
}

fn tlv(data: &[u8], offset: usize) -> Result<(u8, &[u8], usize), String> {
    if offset >= data.len() {
        return Err("DER 越界".into());
    }
    let tag = data[offset];
    let mut cursor = offset + 1;
    if cursor >= data.len() {
        return Err("DER 长度越界".into());
    }
    let first = data[cursor];
    cursor += 1;
    let len = if first & 0x80 == 0 {
        first as usize
    } else {
        let count = (first & 0x7F) as usize;
        if count == 0 || count > 4 || cursor + count > data.len() {
            return Err("DER 长格式非法".into());
        }
        let mut value = 0usize;
        for byte in &data[cursor..cursor + count] {
            value = (value << 8) | *byte as usize;
        }
        cursor += count;
        value
    };
    if cursor + len > data.len() {
        return Err("DER 内容越界".into());
    }
    Ok((tag, &data[cursor..cursor + len], cursor + len))
}

fn der_children(data: &[u8]) -> Result<Vec<(u8, &[u8])>, String> {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset < data.len() {
        let (tag, content, next) = tlv(data, offset)?;
        out.push((tag, content));
        offset = next;
    }
    Ok(out)
}

fn der_text(content: &[u8]) -> String {
    let mut parts = Vec::new();
    for (tag, value) in der_children(content).unwrap_or_default() {
        if tag == 0x0C || tag == 0x13 || tag == 0x16 || tag == 0x1E {
            parts.push(String::from_utf8_lossy(value).to_string());
        }
    }
    parts
        .into_iter()
        .find(|part| !part.is_empty())
        .unwrap_or_else(|| "<empty>".into())
}

fn der_time(content: &[u8]) -> String {
    let text = String::from_utf8_lossy(content).to_string();
    if text.len() == 13 && text.ends_with('Z') {
        // YYMMDDHHMMSSZ → 20YY-MM-DD HH:MM:SS UTC
        format!(
            "20{}-{}-{}-{}:{}:{} UTC",
            &text[0..2],
            &text[2..4],
            &text[4..6],
            &text[6..8],
            &text[8..10],
            &text[10..12]
        )
    } else if text.len() == 15 && text.ends_with('Z') {
        format!(
            "{}-{}-{}-{}:{}:{} UTC",
            &text[0..4],
            &text[4..6],
            &text[6..8],
            &text[8..10],
            &text[10..12],
            &text[12..14]
        )
    } else {
        text
    }
}

fn oid_name(content: &[u8]) -> String {
    match content {
        [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01] => "sha256WithRSAEncryption".into(),
        [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02] => "sha384WithRSAEncryption".into(),
        [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03] => "sha512WithRSAEncryption".into(),
        [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b] => "sha256WithRSAEncryption".into(),
        [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02] => "ecdsaWithSHA256".into(),
        [0x2b, 0x06, 0x01, 0x04, 0x01, 0xd6, 0x79, 0x02, 0x01, 0x01] => "ed25519".into(),
        _ => format!("oid:{}", hex::encode(content)),
    }
}

fn parse_san(content: &[u8]) -> Vec<String> {
    let Ok((_, names, _)) = tlv(content, 0) else {
        return Vec::new();
    };
    let Ok(items) = der_children(names) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|(tag, value)| match tag {
            0x82 => Some(String::from_utf8_lossy(value).to_string()), // dNSName
            0x87 if value.len() == 4 => Some(
                value
                    .iter()
                    .map(|b| b.to_string())
                    .collect::<Vec<_>>()
                    .join("."),
            ),
            0x87 if value.len() == 16 => Some(
                value
                    .chunks(2)
                    .map(|pair| format!("{:02x}{:02x}", pair[0], pair[1]))
                    .collect::<Vec<_>>()
                    .join(":"),
            ),
            _ => None,
        })
        .collect()
}

/// 解析一张 DER 编码的 X.509 证书。
pub fn parse_certificate(der: &[u8]) -> Result<CertInfo, String> {
    let (_, cert, _) = tlv(der, 0)?;
    let (_, tbs, _) = tlv(cert, 0)?;
    let fields = der_children(tbs)?;
    let mut idx = 0;
    // 可选 version [0]
    if fields.get(idx).is_some_and(|(tag, _)| *tag == 0xA0) {
        idx += 1;
    }
    let serial = fields
        .get(idx)
        .map(|(_, v)| hex::encode(v))
        .unwrap_or_default();
    idx += 1;
    let signature_algorithm = fields
        .get(idx)
        .and_then(|(_, v)| der_children(v).ok())
        .and_then(|children| children.first().map(|(_, oid)| oid_name(oid)))
        .unwrap_or_else(|| "unknown".into());
    idx += 1;
    let issuer = fields
        .get(idx)
        .map(|(_, v)| der_text(v))
        .unwrap_or_else(|| "<none>".into());
    idx += 1;
    let validity = fields
        .get(idx)
        .map(|(_, v)| der_children(v).unwrap_or_default())
        .unwrap_or_default();
    let not_before = validity
        .first()
        .map(|(_, v)| der_time(v))
        .unwrap_or_default();
    let not_after = validity
        .get(1)
        .map(|(_, v)| der_time(v))
        .unwrap_or_default();
    idx += 1;
    let subject = fields
        .get(idx)
        .map(|(_, v)| der_text(v))
        .unwrap_or_else(|| "<none>".into());
    idx += 1;
    // subjectPublicKeyInfo
    idx += 1;
    let mut sans = Vec::new();
    while let Some((tag, content)) = fields.get(idx) {
        if *tag == 0xA3 {
            if let Ok(exts) = der_children(content) {
                for (_, ext) in exts {
                    let Ok(parts) = der_children(ext) else {
                        continue;
                    };
                    let is_san = parts
                        .first()
                        .is_some_and(|(_, oid)| *oid == [0x55, 0x1d, 0x11]);
                    if is_san {
                        let raw = parts.get(1).map(|(_, v)| *v).unwrap_or(&[]);
                        // 有些实现把 OCTET STRING 再包一层 SEQUENCE
                        let san_content = tlv(raw, 0).map(|(_, c, _)| c).unwrap_or(raw);
                        sans = parse_san(san_content);
                    }
                }
            }
            break;
        }
        idx += 1;
    }
    Ok(CertInfo {
        serial,
        subject,
        issuer,
        not_before,
        not_after,
        signature_algorithm,
        sans,
        sha256: hex::encode(Sha256::digest(der)),
        bytes: der.len(),
    })
}

/// 连接 host:port 做 TLS 握手并读取证书链。
pub async fn fetch_chain(
    host: &str,
    port: u16,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Vec<CertInfo>, String> {
    let target = format!("{host}:{port}");
    let mut stream = tokio::select! {
        _ = cancel.cancelled() => return Err("TLS 探测已取消".into()),
        result = tokio::time::timeout(timeout, TcpStream::connect(&target)) =>
            result.map_err(|_| "TLS 连接超时".to_string())?
                .map_err(|error| format!("TLS 连接失败: {error}"))?,
    };
    stream
        .write_all(&build_client_hello(host)?)
        .await
        .map_err(|error| format!("TLS 发送失败: {error}"))?;
    let deadline = Instant::now() + timeout;
    let mut certs = Vec::new();
    for _ in 0..16 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let mut header = [0u8; 5];
        tokio::select! {
            _ = cancel.cancelled() => return Err("TLS 探测已取消".into()),
            result = tokio::time::timeout(remaining, stream.read_exact(&mut header)) => {
                result.map_err(|_| "TLS 读取超时".to_string())?
                    .map_err(|_| "TLS 连接提前关闭".to_string())?;
            }
        }
        let content_type = header[0];
        if !matches!(content_type, 0x14..=0x17) {
            let shown = char::from(header[0]);
            return Err(format!(
                "对端响应不是 TLS 记录（首字节 0x{:02x} '{}'，可能是明文 HTTP 或其他服务）；请确认端口或改用 http_fetch http://",
                header[0], shown
            ));
        }
        let length = u16::from_be_bytes([header[3], header[4]]) as usize;
        if length > 256 * 1024 {
            return Err("TLS 记录过大".into());
        }
        let mut payload = vec![0u8; length];
        tokio::select! {
            _ = cancel.cancelled() => return Err("TLS 探测已取消".into()),
            result = tokio::time::timeout(remaining, stream.read_exact(&mut payload)) => {
                result.map_err(|_| "TLS 读取超时（对端未返回完整记录；若服务端仅支持 TLS 1.3/要求客户端证书，证书在加密握手中无法读取）".to_string())?
                    .map_err(|_| "TLS 记录截断".to_string())?;
            }
        }
        if content_type == 0x16 && payload.first() == Some(&0x0B) {
            // Certificate handshake
            let body = &payload[4..];
            if body.len() < 3 {
                return Err("Certificate 报文截断".into());
            }
            let list_len =
                ((body[0] as usize) << 16) | ((body[1] as usize) << 8) | body[2] as usize;
            let mut offset = 3;
            let end = body.len().min(3 + list_len);
            while offset + 3 <= end {
                let cert_len = ((body[offset] as usize) << 16)
                    | ((body[offset + 1] as usize) << 8)
                    | body[offset + 2] as usize;
                offset += 3;
                if offset + cert_len > end {
                    break;
                }
                if let Ok(info) = parse_certificate(&body[offset..offset + cert_len]) {
                    certs.push(info);
                }
                offset += cert_len;
            }
            break;
        }
        if content_type == 0x15 {
            let level = payload.first().copied().unwrap_or(0);
            let description = payload.get(1).copied().unwrap_or(0);
            let hint = match description {
                40 => "；可能是协议版本/套件/扩展不匹配，或该端口不是 TLS 服务",
                70 => "；服务端不支持 TLS 1.2（可能仅支持 TLS 1.3/更旧协议）",
                112 => "；SNI 被拒（证书/域名配置不匹配）",
                116 => "；服务端要求客户端证书（mTLS）",
                _ => "",
            };
            return Err(format!(
                "TLS 握手被对端拒绝（alert level={level} description={description} {}）{hint}",
                alert_name(description)
            ));
        }
    }
    if certs.is_empty() {
        return Err("未获取到 TLS 证书".into());
    }
    Ok(certs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_hello_contains_sni() {
        let hello = build_client_hello("example.com").unwrap();
        assert_eq!(hello[0], 0x16);
        assert_eq!(&hello[5..6], &[0x01]);
        assert!(hello.windows(11).any(|w| w == b"example.com"));
        // supported_groups 扩展存在
        assert!(hello.windows(2).any(|w| w == [0x00, 0x0a]));
        // 不提供 TLS 1.3 版本协商
        assert!(!hello.windows(2).any(|w| w == [0x03, 0x04]));
    }

    #[test]
    fn client_hello_omits_sni_for_ip_literal_and_maps_alerts() {
        let hello = build_client_hello("192.168.1.16").unwrap();
        assert!(
            !hello.windows(11).any(|w| w == b"192.168.1.16"),
            "IP 字面量不应写入 SNI"
        );
        assert!(hello.windows(2).any(|w| w == [0x00, 0x0a]), "supported_groups");
        assert_eq!(alert_name(40), "handshake_failure");
        assert_eq!(alert_name(112), "unrecognized_name");
        assert_eq!(alert_name(70), "protocol_version");
    }

    #[test]
    fn der_tlv_parses_lengths_and_rejects_overflow() {
        let mut data = vec![0x30, 0x82, 0x01, 0x00];
        data.extend_from_slice(&vec![0xAA; 256]);
        let (tag, content, next) = tlv(&data, 0).unwrap();
        assert_eq!(tag, 0x30);
        assert_eq!(content.len(), 256);
        assert_eq!(next, data.len());
        assert!(tlv(&[0x30, 0x82, 0x01, 0x00], 0).is_err());
        assert!(tlv(&[0x30, 0x80], 0).is_err());
    }
}
