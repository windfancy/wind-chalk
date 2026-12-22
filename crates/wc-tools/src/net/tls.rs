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
    let mut sni = Vec::new();
    sni.extend_from_slice(&[0x00]); // host_name
    sni.extend_from_slice(&u16_be(host_bytes.len() as u16));
    sni.extend_from_slice(host_bytes);
    let mut sni_ext = Vec::new();
    sni_ext.extend_from_slice(&u16_be(sni.len() as u16));
    sni_ext.extend_from_slice(&sni);

    let mut extensions = Vec::new();
    extensions.extend_from_slice(&u16_be(0x0000)); // server_name
    extensions.extend_from_slice(&u16_be(sni_ext.len() as u16));
    extensions.extend_from_slice(&sni_ext);
    // supported_versions: TLS 1.3 + TLS 1.2
    extensions.extend_from_slice(&u16_be(0x002b));
    extensions.extend_from_slice(&u16_be(3));
    extensions.push(2);
    extensions.extend_from_slice(&u16_be(0x0304));
    extensions.extend_from_slice(&u16_be(0x0303));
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

    let mut body = Vec::new();
    body.extend_from_slice(&[0x03, 0x03]); // legacy_version TLS 1.2
    body.extend_from_slice(&[0x00; 32]); // random
    body.push(0x00); // session_id len
    let ciphers: [u16; 8] = [
        0x1301, 0x1302, 0x1303, 0xc02b, 0xc02f, 0xc02c, 0xc030, 0x009e,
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
    record.extend_from_slice(&[0x03, 0x01]);
    record.extend_from_slice(&u16_be(handshake.len() as u16));
    record.extend_from_slice(&handshake);
    Ok(record)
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
            0x87 if value.len() == 4 => {
                Some(value.iter().map(|b| b.to_string()).collect::<Vec<_>>().join("."))
            }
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
    let serial = fields.get(idx).map(|(_, v)| hex::encode(v)).unwrap_or_default();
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
        let length = u16::from_be_bytes([header[3], header[4]]) as usize;
        if length > 256 * 1024 {
            return Err("TLS 记录过大".into());
        }
        let mut payload = vec![0u8; length];
        tokio::select! {
            _ = cancel.cancelled() => return Err("TLS 探测已取消".into()),
            result = tokio::time::timeout(remaining, stream.read_exact(&mut payload)) => {
                result.map_err(|_| "TLS 读取超时".to_string())?
                    .map_err(|_| "TLS 记录截断".to_string())?;
            }
        }
        if content_type == 0x16 && payload.first() == Some(&0x0B) {
            // Certificate handshake
            let body = &payload[4..];
            if body.len() < 3 {
                return Err("Certificate 报文截断".into());
            }
            let list_len = ((body[0] as usize) << 16) | ((body[1] as usize) << 8) | body[2] as usize;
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
            return Err("TLS 握手被对端拒绝（alert）".into());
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
