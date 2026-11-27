//! ubus HTTP 传输：极小的同步 HTTP/1.1 POST（纯 std，不引入 reqwest/ureq）。
//!
//! ## 为什么必须解析状态行（安全相关）
//!
//! rpcd 走 uhttpd，异常时会返回 HTML 错误页，而不是 ubus JSON。旧实现只按
//! 第一个 `\r\n\r\n` 切头、把剩下的当正文，于是：
//!
//! - 404/500 的 HTML 让 JSON 解析失败 → 调用方 `Err` → **登录闸门放行**；
//! - `Transfer-Encoding: chunked` 的正文带着 chunk 长度前缀，JSON 同样解析失败。
//!
//! 两者叠加等于「ubus 一坏，鉴权就失效」。现在这里把失败分成两类：
//!
//! - [`PostError::Unavailable`]：连接/超时（rpcd 没起来）—— 调用方可以按
//!   「降级放行」处理（与配置注释一致）；
//! - [`PostError::Rejected`]：HTTP 有明确响应但非 2xx / 正文不可解析 ——
//!   调用方必须**拒绝**，不能当成「ubus 不可用」。

use std::io::{Read, Write};
use std::net::TcpStream;

use super::UbusClient;

/// POST 失败的两类语义（见模块注释）。
#[derive(Debug)]
pub enum PostError {
    /// 连不上 / 读超时 / 写失败：rpcd 可能没起来。
    Unavailable(String),
    /// 有 HTTP 响应，但状态非 2xx 或正文无法解码。
    Rejected(String),
}

impl PostError {
    /// 是否属于「服务不可用」（允许调用方降级）。
    pub fn is_unavailable(&self) -> bool {
        matches!(self, PostError::Unavailable(_))
    }
}

impl std::fmt::Display for PostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PostError::Unavailable(s) => write!(f, "ubus 不可用: {s}"),
            PostError::Rejected(s) => write!(f, "ubus 拒绝请求: {s}"),
        }
    }
}

/// 响应体上限：ubus 响应都是小 JSON，1 MiB 足够，避免被异常服务灌爆内存。
const MAX_BODY: usize = 1 << 20;

/// 向 rpcd 发一个 POST，返回**去掉响应头后**的正文（兼容层）。
pub fn post(client: &UbusClient, body: &str) -> crate::error::Result<String> {
    post_checked(client, body).map_err(|e| crate::error::msg(e.to_string()))
}

/// 发 POST 并区分失败类别（鉴权路径必须用这个）。
pub fn post_checked(client: &UbusClient, body: &str) -> std::result::Result<String, PostError> {
    let addr = format!("{}:{}", client.host, client.port);
    let mut stream = TcpStream::connect(&addr).map_err(|e| {
        PostError::Unavailable(format!("连不上 ubus {addr}: {e}"))
    })?;
    stream.set_read_timeout(Some(client.timeout)).ok();
    stream.set_write_timeout(Some(client.timeout)).ok();

    let req = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        client.path,
        client.host,
        body.len(),
        body
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| PostError::Unavailable(format!("写 ubus 请求失败: {e}")))?;

    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .map_err(|e| PostError::Unavailable(format!("读 ubus 响应失败: {e}")))?;
    parse_response(&buf)
}

/// 解析 HTTP 响应（状态行 + 头 + 正文）。
fn parse_response(raw: &[u8]) -> std::result::Result<String, PostError> {
    let split = find(raw, b"\r\n\r\n")
        .ok_or_else(|| PostError::Rejected("ubus 响应缺少 HTTP 头分隔".to_string()))?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| PostError::Rejected(format!("ubus 状态行无法解析: {status_line:?}")))?;
    if !(200..300).contains(&status) {
        return Err(PostError::Rejected(format!(
            "ubus HTTP {status}: {}",
            status_line.trim()
        )));
    }

    let mut chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().ok();
            }
        }
    }

    let body = &raw[split + 4..];
    let body = if chunked {
        dechunk(body)?
    } else {
        match content_length {
            Some(n) if n < body.len() => body[..n].to_vec(),
            Some(n) if n > body.len() => {
                return Err(PostError::Rejected(format!(
                    "ubus 正文长度不足：声明 {n}，实收 {}",
                    body.len()
                )))
            }
            _ => body.to_vec(),
        }
    };
    if body.len() > MAX_BODY {
        return Err(PostError::Rejected("ubus 正文超过上限".to_string()));
    }
    String::from_utf8(body)
        .map_err(|e| PostError::Rejected(format!("ubus 正文不是 UTF-8: {e}")))
}

/// chunked 解码（RFC 7230 §4.1）。
fn dechunk(mut body: &[u8]) -> std::result::Result<Vec<u8>, PostError> {
    let mut out = Vec::new();
    loop {
        let line_end = find(body, b"\r\n")
            .ok_or_else(|| PostError::Rejected("chunked 正文缺少行尾".to_string()))?;
        let size_text = String::from_utf8_lossy(&body[..line_end]);
        let size_text = size_text.split(';').next().unwrap_or("").trim().to_string();
        let size = usize::from_str_radix(&size_text, 16).map_err(|_| {
            PostError::Rejected(format!("chunk 长度非法: {size_text:?}"))
        })?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if size > body.len() {
            return Err(PostError::Rejected("chunked 片段被截断".to_string()));
        }
        out.extend_from_slice(&body[..size]);
        if out.len() > MAX_BODY {
            return Err(PostError::Rejected("chunked 正文超过上限".to_string()));
        }
        body = &body[size..];
        if !body.starts_with(b"\r\n") {
            return Err(PostError::Rejected("chunk 结尾缺少 CRLF".to_string()));
        }
        body = &body[2..];
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(status: &str, headers: &str, body: &str) -> Vec<u8> {
        format!("{status}\r\n{headers}\r\n\r\n{body}").into_bytes()
    }

    #[test]
    fn parses_plain_json_response() {
        let raw = response(
            "HTTP/1.1 200 OK",
            "Content-Type: application/json\r\nContent-Length: 7",
            "{\"a\":1}",
        );
        assert_eq!(parse_response(&raw).unwrap(), "{\"a\":1}");
    }

    #[test]
    fn non_2xx_is_rejected_not_unavailable() {
        let raw = response("HTTP/1.1 500 Internal Server Error", "Content-Length: 0", "");
        match parse_response(&raw) {
            Err(e) => {
                assert!(!e.is_unavailable(), "明确错误不能被当成 ubus 不可用: {e}");
            }
            Ok(_) => panic!("5xx 必须拒绝"),
        }
    }

    #[test]
    fn garbage_without_headers_is_rejected() {
        assert!(matches!(
            parse_response(b"<html>not http</html>"),
            Err(PostError::Rejected(_))
        ));
    }

    #[test]
    fn decodes_chunked_body() {
        let raw = response(
            "HTTP/1.1 200 OK",
            "Transfer-Encoding: chunked",
            "4\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\n\r\n",
        );
        assert_eq!(parse_response(&raw).unwrap(), "{\"a\":1}");
    }

    #[test]
    fn truncated_content_length_is_rejected() {
        let raw = response("HTTP/1.1 200 OK", "Content-Length: 99", "{}");
        assert!(matches!(
            parse_response(&raw),
            Err(PostError::Rejected(_))
        ));
    }
}
