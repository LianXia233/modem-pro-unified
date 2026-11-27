//! HTTP/1.1 的最小协议类型（替代已移除的 `tiny_http`）。
//!
//! 设计目标只有一个：让 100+ 个同步 handler 的签名与调用方式**保持不变**。
//! 因此这里刻意复刻了 tiny_http 的四个类型（`Method` / `Header` / `Response` /
//! `StatusCode`）以及 `Request` 的常用方法（`url` / `method` / `headers` /
//! `remote_addr` / `as_reader` / `respond`），内部则改由 [`super::server`] 的
//! Tokio 连接任务驱动：
//!
//! ```text
//! TcpStream ──解析──▶ Request { 一次性 oneshot 回执 }
//!                         │
//!                         └─ spawn_blocking 执行 handler（业务/串口是同步的）
//!                                      │
//!                         Request::respond(Response) ──oneshot──▶ 连接任务写回
//! ```
//!
//! `Request` 只暴露「读请求 + 回响应」，不持有 socket：handler 在阻塞线程里
//! 运行时，连接任务仍可以自由处理别的连接；写回动作由 Tokio 侧完成，永远不会
//! 出现「handler 阻塞 reactor」的路径。
//!
//! 注意：`respond` 是**一次性**的。handler 把 `Request` 消费掉后若没有回执，
//! 连接任务会看到 oneshot 被 drop，按 500 处理（而不是让客户端干等）。

use std::io::{Cursor, Read};
use std::net::SocketAddr;

use tokio::sync::oneshot;

use crate::error::{msg, Result};

/// 请求方法（只区分 GET / POST；其余归入 `Other`，与旧实现一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Other,
}

impl Method {
    /// 从请求行的方法名解析（大小写不敏感）。
    pub fn parse(raw: &str) -> Method {
        if raw.eq_ignore_ascii_case("GET") {
            Method::Get
        } else if raw.eq_ignore_ascii_case("POST") {
            Method::Post
        } else {
            Method::Other
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Other => "OTHER",
        }
    }
}

/// 一个请求/响应头。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub name: String,
    pub value: String,
}

impl Header {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }

    /// 兼容 tiny_http 的构造方式（非法字节在本实现里不可能出现，永远成功）。
    pub fn from_bytes(
        name: &[u8],
        value: &[u8],
    ) -> std::result::Result<Self, std::convert::Infallible> {
        Ok(Self {
            name: String::from_utf8_lossy(name).into_owned(),
            value: String::from_utf8_lossy(value).into_owned(),
        })
    }

    /// 头名是否等于 `name`（大小写不敏感）。
    pub fn is(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    pub fn as_str(&self) -> &str {
        &self.value
    }
}

/// HTTP 状态码包装（与 tiny_http 同名，减少 handler 改动）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusCode(pub u16);

impl StatusCode {
    pub fn as_u16(self) -> u16 {
        self.0
    }
}

impl From<u16> for StatusCode {
    fn from(v: u16) -> Self {
        StatusCode(v)
    }
}

/// 要回给客户端的响应（由 handler 构造，连接任务负责序列化写回）。
#[derive(Debug, Clone)]
pub struct Response {
    pub(crate) status: u16,
    pub(crate) headers: Vec<Header>,
    pub(crate) body: Vec<u8>,
}

impl Response {
    pub fn from_string(body: String) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body: body.into_bytes(),
        }
    }

    pub fn from_bytes(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body,
        }
    }

    pub fn with_status_code(mut self, code: StatusCode) -> Self {
        self.status = code.0;
        self
    }

    pub fn with_header(mut self, header: Header) -> Self {
        self.headers.push(header);
        self
    }

    pub fn status(&self) -> u16 {
        self.status
    }

    pub fn body(&self) -> &[u8] {
        &self.body
    }

    pub fn headers(&self) -> &[Header] {
        &self.headers
    }
}

/// 一次已解析完成的 HTTP 请求。
///
/// `reply` 是**唯一**的回执通道：`respond` 消费 `self` 并 `send(response)`。
/// 这样即便 handler 提前 `return Err(...)` 而没回执，发送端也会随 `self` 一起
/// drop，连接任务据此回 500 —— 不会出现「连接悬空、页面等到超时」。
pub struct Request {
    method: Method,
    url: String,
    headers: Vec<Header>,
    peer: SocketAddr,
    body: Cursor<Vec<u8>>,
    reply: Option<oneshot::Sender<Response>>,
}

impl Request {
    pub(crate) fn new(
        method: Method,
        url: String,
        headers: Vec<Header>,
        body: Vec<u8>,
        peer: SocketAddr,
        reply: oneshot::Sender<Response>,
    ) -> Self {
        Self {
            method,
            url,
            headers,
            peer,
            body: Cursor::new(body),
            reply: Some(reply),
        }
    }

    pub fn method(&self) -> Method {
        self.method
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// 全部请求头（保持到达顺序）。
    pub fn headers(&self) -> &[Header] {
        &self.headers
    }

    /// 取第一个同名头（大小写不敏感）。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|h| h.is(name))
            .map(|h| h.value.as_str())
    }

    /// 取全部同名头（如多个 Cookie 行）。
    pub fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers
            .iter()
            .filter(move |h| h.is(name))
            .map(|h| h.value.as_str())
    }

    pub fn remote_addr(&self) -> Option<SocketAddr> {
        Some(self.peer)
    }

    /// 请求体读取器（handler 里 `read_to_string` 用）。
    pub fn as_reader(&mut self) -> &mut dyn Read {
        &mut self.body
    }

    /// 回一个响应。重复调用返回错误（第二次没有通道可发）。
    pub fn respond(mut self, response: Response) -> Result<()> {
        match self.reply.take() {
            Some(tx) => tx
                .send(response)
                .map_err(|_| msg("客户端连接已断开，响应未能送达")),
            None => Err(msg("本次请求已经回过响应")),
        }
    }
}

/// 解析后的请求头信息（连接层内部使用；WS 升级也要看它）。
pub(crate) struct HeadInfo {
    pub method: Method,
    pub target: String,
    pub version: (u8, u8),
    pub headers: Vec<Header>,
}

impl HeadInfo {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|h| h.is(name))
            .map(|h| h.value.as_str())
    }

    /// 请求是否要求关闭连接。
    pub fn wants_close(&self) -> bool {
        let conn = self.header("connection").unwrap_or("");
        let has = |token: &str| {
            conn.split(',')
                .any(|t| t.trim().eq_ignore_ascii_case(token))
        };
        if has("close") {
            return true;
        }
        // HTTP/1.0 默认关闭，除非显式 keep-alive
        self.version == (1, 0) && !has("keep-alive")
    }

    /// 是否为 WebSocket 升级请求（路径必须是两个推送端点之一）。
    pub fn is_websocket(&self) -> bool {
        if self.method != Method::Get {
            return false;
        }
        let upgrade = self.header("upgrade").unwrap_or("");
        if !upgrade.eq_ignore_ascii_case("websocket") {
            return false;
        }
        let path = self.target.split('?').next().unwrap_or("");
        path == "/ws" || path == "/display/ws"
    }
}

/// 解析请求头（`head` 必须包含结尾的空行）。
///
/// 宽松处理：畸形头行直接忽略，只有请求行解析失败才算错误 —— 与 tiny_http
/// 的容错口径接近，避免一个奇怪的代理头把整个接口打成 400。
pub(crate) fn parse_head(head: &[u8]) -> std::result::Result<HeadInfo, String> {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method_raw = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let version_raw = parts.next().unwrap_or("HTTP/1.1");
    if method_raw.is_empty() || target.is_empty() {
        return Err("请求行格式不正确".to_string());
    }
    let version = match version_raw {
        "HTTP/1.0" => (1, 0),
        _ => (1, 1),
    };
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        // 头部折行（obs-fold）已被 RFC 7230 废弃：忽略续行，避免被用来走私请求。
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            if name.is_empty() || name.len() > 128 {
                continue;
            }
            headers.push(Header::new(name, value.trim()));
        }
    }
    Ok(HeadInfo {
        method: Method::parse(method_raw),
        target: target.to_string(),
        version,
        headers,
    })
}

/// 状态码对应的原因短语。
pub(crate) fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_parse_is_case_insensitive() {
        assert_eq!(Method::parse("get"), Method::Get);
        assert_eq!(Method::parse("POST"), Method::Post);
        assert_eq!(Method::parse("PUT"), Method::Other);
    }

    #[test]
    fn parse_head_extracts_request_line_and_headers() {
        let head = b"GET /api/snapshot?modem_id=1 HTTP/1.1\r\n\
                     Host: 192.168.1.1:9527\r\n\
                     Cookie: modemd_sess=abc\r\n\
                     X-Real-IP: 192.168.1.9\r\n\r\n";
        let info = parse_head(head).expect("应能解析");
        assert_eq!(info.method, Method::Get);
        assert_eq!(info.target, "/api/snapshot?modem_id=1");
        assert_eq!(info.version, (1, 1));
        assert_eq!(info.header("host"), Some("192.168.1.1:9527"));
        assert_eq!(info.header("X-Real-IP"), Some("192.168.1.9"));
        assert!(!info.wants_close());
        assert!(!info.is_websocket());
    }

    #[test]
    fn parse_head_rejects_garbage_request_line() {
        assert!(parse_head(b"\r\n\r\n").is_err());
        assert!(parse_head(b"GET\r\n\r\n").is_err());
    }

    #[test]
    fn parse_head_ignores_obs_fold_and_bad_headers() {
        let head = b"POST /api/at HTTP/1.1\r\n\
                     : empty-name\r\n\
                     X-A: 1\r\n\
                     \tcontinued\r\n\r\n";
        let info = parse_head(head).expect("应能解析");
        assert_eq!(info.headers.len(), 1);
        assert_eq!(info.headers[0].name, "X-A");
    }

    #[test]
    fn connection_close_semantics() {
        let close = parse_head(b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n").unwrap();
        assert!(close.wants_close());
        let keep = parse_head(b"GET / HTTP/1.1\r\nConnection: keep-alive\r\n\r\n").unwrap();
        assert!(!keep.wants_close());
        // HTTP/1.0 默认关闭
        let old = parse_head(b"GET / HTTP/1.0\r\n\r\n").unwrap();
        assert!(old.wants_close());
        let old_keep =
            parse_head(b"GET / HTTP/1.0\r\nConnection: Keep-Alive\r\n\r\n").unwrap();
        assert!(!old_keep.wants_close());
    }

    #[test]
    fn websocket_detection_requires_upgrade_and_push_path() {
        let ws = parse_head(
            b"GET /ws HTTP/1.1\r\nUpgrade: WebSocket\r\nConnection: Upgrade\r\n\r\n",
        )
        .unwrap();
        assert!(ws.is_websocket());
        let display = parse_head(
            b"GET /display/ws?key=k HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
        )
        .unwrap();
        assert!(display.is_websocket());
        // 普通路径带 Upgrade 头也不算
        let other = parse_head(
            b"GET /api/version HTTP/1.1\r\nUpgrade: websocket\r\n\r\n",
        )
        .unwrap();
        assert!(!other.is_websocket());
        // POST 不算
        let post = parse_head(
            b"POST /ws HTTP/1.1\r\nUpgrade: websocket\r\n\r\n",
        )
        .unwrap();
        assert!(!post.is_websocket());
    }

    #[test]
    fn request_respond_is_one_shot() {
        let (tx, mut rx) = oneshot::channel();
        let req = Request::new(
            Method::Get,
            "/api/version".to_string(),
            Vec::new(),
            b"hello".to_vec(),
            "127.0.0.1:1".parse().unwrap(),
            tx,
        );
        req.respond(Response::from_string("{}".into())).unwrap();
        let resp = rx.try_recv().expect("应收到响应");
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.body(), b"{}");
    }
}
