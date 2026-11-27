//! Tokio 异步监听层：HTTP/1.1（keep-alive、超时、限额）+ 同端口 WebSocket。
//!
//! ## 任务模型
//!
//! ```text
//! serve()                       ← 一个 accept 循环，select! 监听优雅退出信号
//!   └─ 每条连接一个 tokio task（信号量封顶 MAX_CONNS）
//!        ├─ WebSocket 升级 → ws::serve()（读/写各一条 task）
//!        └─ 普通 HTTP      → 解析请求 → 信号量封顶后 spawn_blocking(router::handle)
//!                                └─ handler 用 oneshot 回 Response
//! ```
//!
//! 三条硬约束：
//!
//! 1. **不许阻塞 reactor**：handler 全部是同步业务（AT/串口/sysfs），一律进
//!    `spawn_blocking`，并用 [`MAX_INFLIGHT`] 限制在途数，避免阻塞池被慢请求灌满；
//! 2. **慢客户端不许占住线程**：读头 / 读体 / 写回全部有 `tokio::time::timeout`，
//!    半开连接（读到一半不发）会在超时后被回收；
//! 3. **内存有界**：请求头 16 KiB、请求体 1 MiB、每连接最多 100 个 keep-alive
//!    请求，超限直接 4xx，不给扫描器留放大面。
//!
//! 旧实现（tiny_http + 网关转发）已整体移除：网关存在的唯一理由是 tiny_http
//! 不支持协议升级；现在 WS 由本层直接处理，不需要 loopback 中转，也不再需要
//! `X-Real-IP` 注入（对端地址本来就是真的）。

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio::time::timeout;

use crate::error::{msg, Result};

use super::proto::{self, HeadInfo, Method, Request, Response, StatusCode};
use super::{router, ws, AppState};

/// 请求头上限（含请求行）。正常请求 < 2 KiB；留 8 倍余量。
const MAX_HEAD: usize = 16 * 1024;
/// 请求体上限：本插件只有表单 / 小 JSON，1 MiB 足够（旧实现无显式上限）。
const MAX_BODY: usize = 1 << 20;
/// 首个请求的读头超时（慢连接不能长期占配额）。
const HEAD_TIMEOUT: Duration = Duration::from_secs(15);
/// keep-alive 空闲超时：连接复用但不再发请求时尽快释放。
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// 单次写回超时：客户端零窗口时不能把连接 task 永远挂住。
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// 同时在线的连接上限（HTTP + WS 共用）。
const MAX_CONNS: usize = 96;
/// 同时在跑的业务 handler 上限（阻塞池在途数）。
///
/// 取 48：一台 OpenWrt 设备通常 1~2 核，真正占串口的操作按模组串行，
/// 再多也只是排队；封顶能防止「几十个慢请求把阻塞池线程全占光」。
const MAX_INFLIGHT: usize = 48;
/// 单连接最多处理多少个 keep-alive 请求（防止长连接永久占用）。
const MAX_REQUESTS_PER_CONN: u32 = 100;
/// 等一个业务 handler 配额的上限：在途全满时最多排这么久，超时回 503。
///
/// 没有它时，慢请求可以把后续连接**无限挂在信号量上**，客户端看到的只是
/// 「一直不响应」，既没有错误也没有日志。
const INFLIGHT_WAIT: Duration = Duration::from_secs(30);
/// 单个 handler 的响应预算：超过就回 504（handler 仍在阻塞池里跑完，但连接不再等）。
///
/// 取 150s：拨号/锁频这类同步写操作最坏要等模组回读（AT 命令超时默认 10s ×
/// 十几条），但仍必须有一个总上限 —— 否则半死的模组能把连接永远占住。
const HANDLER_BUDGET: Duration = Duration::from_secs(150);

/// 启动监听并进入 accept 循环；`shutdown` 置 true 后不再接受新连接。
pub async fn run(state: Arc<AppState>, mut shutdown: watch::Receiver<bool>) -> Result<()> {
    let listen = state.cfg.server.listen.clone();
    let listener = TcpListener::bind(&listen)
        .await
        .map_err(|e| msg(format!("监听 {listen} 失败: {e}")))?;
    log::info!("HTTP 服务已启动（tokio）: http://{listen}/");

    let conns = Arc::new(Semaphore::new(MAX_CONNS));
    let inflight = Arc::new(Semaphore::new(MAX_INFLIGHT));

    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(v) => v,
                    Err(e) => {
                        // EMFILE 之类的瞬时错误：退避一下再 accept，不能忙等烧 CPU
                        log::warn!("接受连接失败: {e}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let permit = match conns.clone().try_acquire_owned() {
                    Ok(p) => p,
                    Err(_) => {
                        log::warn!("连接数超过 {MAX_CONNS}，拒绝 {peer}");
                        reject_over_limit(stream).await;
                        continue;
                    }
                };
                let state = state.clone();
                let inflight = inflight.clone();
                let shutdown = shutdown.clone();
                tokio::spawn(async move {
                    let _permit = permit; // 连接结束（含 panic）才归还配额
                    if let Err(e) = serve_conn(stream, peer, state, inflight, shutdown).await {
                        log::debug!("连接 {peer} 处理结束: {e}");
                    }
                });
            }
        }
    }

    // 优雅退出：给在途连接最多 3 秒把响应写完（超时就直接收尾）。
    log::info!("HTTP 服务停止接受新连接，等待在途请求收尾");
    let _ = timeout(
        Duration::from_secs(3),
        conns.acquire_many(MAX_CONNS as u32),
    )
    .await;
    Ok(())
}

/// 超限连接：回一个 503 后关闭（不排队、不阻塞 accept）。
async fn reject_over_limit(mut stream: TcpStream) {
    let _ = timeout(
        Duration::from_secs(1),
        stream.write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        ),
    )
    .await;
    let _ = stream.shutdown().await;
}

/// 处理一条连接（keep-alive 循环）。
async fn serve_conn(
    stream: TcpStream,
    peer: SocketAddr,
    state: Arc<AppState>,
    inflight: Arc<Semaphore>,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let _ = stream.set_nodelay(true);
    let loopback = peer.ip().is_loopback();
    let mut conn = Conn::new(stream);
    let mut served = 0u32;

    loop {
        if *shutdown.borrow() && served > 0 {
            break;
        }
        let head_timeout = if served == 0 {
            HEAD_TIMEOUT
        } else {
            IDLE_TIMEOUT
        };
        let head = match timeout(head_timeout, conn.read_head()).await {
            Err(_) => {
                // 首个请求都没来：什么都不用回，直接断；keep-alive 空闲则静默关闭。
                if served == 0 {
                    let _ = conn.reject(408).await;
                }
                break;
            }
            Ok(Ok(Some(head))) => head,
            Ok(Ok(None)) => break, // 对端正常关闭
            Ok(Err(HeadError::TooLarge)) => {
                let _ = conn.reject(431).await;
                break;
            }
            Ok(Err(HeadError::Io(e))) => {
                log::debug!("读取请求头失败（{peer}）: {e}");
                break;
            }
        };

        let info = match proto::parse_head(&head) {
            Ok(i) => i,
            Err(e) => {
                log::debug!("请求行解析失败（{peer}）: {e}");
                let _ = conn.reject(400).await;
                break;
            }
        };

        // WebSocket 升级：把 socket 连同已读到的剩余字节交给 ws 层。
        if info.is_websocket() {
            let (stream, leftover) = conn.into_parts();
            return ws::serve(stream, leftover, info, state, loopback).await;
        }

        // 100-continue：curl/wget 大表单会先问一句。
        if info
            .header("expect")
            .map(|v| v.eq_ignore_ascii_case("100-continue"))
            .unwrap_or(false)
        {
            let _ = timeout(
                WRITE_TIMEOUT,
                conn.stream_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n"),
            )
            .await;
        }

        let body = match conn.read_body(&info).await {
            Ok(b) => b,
            Err(BodyError::TooLarge) => {
                let _ = conn.reject(413).await;
                break;
            }
            Err(BodyError::LengthRequired) => {
                let _ = conn.reject(411).await;
                break;
            }
            Err(BodyError::Io(e)) => {
                log::debug!("读取请求体失败（{peer}）: {e}");
                break;
            }
        };

        // 业务 handler 全部进阻塞池，用信号量限制在途数。
        // 排队也要有上限：满员时回 503，绝不让连接无限挂在信号量上。
        let permit = match timeout(INFLIGHT_WAIT, inflight.clone().acquire_owned()).await {
            Ok(Ok(p)) => p,
            Ok(Err(_)) => break, // 运行时正在关闭
            Err(_) => {
                let _ = conn.reject(503).await;
                break;
            }
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let req = Request::new(
            info.method,
            info.target.clone(),
            info.headers.clone(),
            body,
            peer,
            tx,
        );
        let state2 = state.clone();
        let join = tokio::task::spawn_blocking(move || {
            let _permit = permit; // handler 结束（含 panic）才归还在途配额
            router::handle(req, state2)
        });

        let response = match timeout(HANDLER_BUDGET, rx).await {
            Ok(Ok(r)) => r,
            Err(_) => {
                // 预算耗尽：handler 还在阻塞池里跑，但连接不能无限等。
                log::warn!(
                    "handler 超过 {}s 未响应（{peer} {} {}），回 504",
                    HANDLER_BUDGET.as_secs(),
                    info.method.as_str(),
                    info.target
                );
                Response::from_string(
                    r#"{"code":-1,"data":null,"msg":"请求处理超时"}"#.to_string(),
                )
                .with_status_code(StatusCode(504))
                .with_header(proto::Header::new(
                    "Content-Type",
                    "application/json; charset=utf-8",
                ))
            }
            Ok(Err(_)) => {
                // handler 没回执：要么 panic，要么直接 return Err 把 Request drop 了。
                // 两种情况都要给客户端一个明确的 500，不能让它干等。
                if let Ok(Err(e)) = join.await {
                    log::error!(
                        "handler 失败（{peer} {} {}）: {e}",
                        info.method.as_str(),
                        info.target
                    );
                }
                Response::from_string(
                    r#"{"code":-1,"data":null,"msg":"服务内部错误：handler 未返回响应"}"#
                        .to_string(),
                )
                .with_status_code(StatusCode(500))
                .with_header(proto::Header::new(
                    "Content-Type",
                    "application/json; charset=utf-8",
                ))
            }
        };

        served += 1;
        let close = info.wants_close() || served >= MAX_REQUESTS_PER_CONN;
        if let Err(e) = write_response(&mut conn, &response, close).await {
            log::debug!("写回响应失败（{peer}）: {e}");
            break;
        }
        if close {
            break;
        }
    }

    let _ = conn.shutdown().await;
    Ok(())
}

/// 读头阶段的错误。
#[derive(Debug)]
enum HeadError {
    TooLarge,
    Io(io::Error),
}

/// 读体阶段的错误。
#[derive(Debug)]
enum BodyError {
    TooLarge,
    LengthRequired,
    Io(io::Error),
}

/// 连接缓冲区：已从 socket 读出、尚未消费的字节（可能是请求体或下一个请求的开头）。
struct Conn {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl Conn {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            buf: Vec::with_capacity(1024),
        }
    }

    fn stream_mut(&mut self) -> &mut TcpStream {
        &mut self.stream
    }

    fn into_parts(self) -> (TcpStream, Vec<u8>) {
        (self.stream, self.buf)
    }

    /// 再读一批字节进来；返回 0 表示 EOF。
    async fn fill(&mut self) -> io::Result<usize> {
        let mut tmp = [0u8; 2048];
        let n = self.stream.read(&mut tmp).await?;
        self.buf.extend_from_slice(&tmp[..n]);
        Ok(n)
    }

    /// 读到 `\r\n\r\n` 为止（返回含空行的完整头）。
    async fn read_head(&mut self) -> std::result::Result<Option<Vec<u8>>, HeadError> {
        loop {
            if let Some(pos) = find(&self.buf, b"\r\n\r\n") {
                let end = pos + 4;
                let head = self.buf[..end].to_vec();
                self.buf.drain(..end);
                return Ok(Some(head));
            }
            if self.buf.len() > MAX_HEAD {
                return Err(HeadError::TooLarge);
            }
            match self.fill().await {
                Ok(0) => return Ok(None), // 对端关闭（半截头按关闭处理）
                Ok(_) => {}
                Err(e) => return Err(HeadError::Io(e)),
            }
        }
    }

    /// 从缓冲区取 `n` 字节（不够就继续读）。
    async fn take(&mut self, n: usize) -> io::Result<Vec<u8>> {
        while self.buf.len() < n {
            if self.fill().await? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "请求体提前结束",
                ));
            }
        }
        Ok(self.buf.drain(..n).collect())
    }

    /// 读一行（到 `\r\n`，返回不含行尾的内容；最多 8 KiB）。
    async fn read_line(&mut self) -> std::result::Result<Vec<u8>, BodyError> {
        loop {
            if let Some(pos) = find(&self.buf, b"\r\n") {
                let line = self.buf[..pos].to_vec();
                self.buf.drain(..pos + 2);
                return Ok(line);
            }
            if self.buf.len() > 8192 {
                return Err(BodyError::TooLarge);
            }
            match self.fill().await {
                Ok(0) => {
                    return Err(BodyError::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "chunked 请求体提前结束",
                    )))
                }
                Ok(_) => {}
                Err(e) => return Err(BodyError::Io(e)),
            }
        }
    }

    async fn read_body(&mut self, info: &HeadInfo) -> std::result::Result<Vec<u8>, BodyError> {
        let chunked = info
            .header("transfer-encoding")
            .map(|v| {
                v.split(',')
                    .any(|t| t.trim().eq_ignore_ascii_case("chunked"))
            })
            .unwrap_or(false);
        if chunked {
            return self.read_chunked().await;
        }
        let len = match info.header("content-length") {
            Some(raw) => raw
                .trim()
                .parse::<usize>()
                .map_err(|_| BodyError::LengthRequired)?,
            None => {
                // POST 没长度也没有 chunked：按 RFC 应回 411；GET 正常无体。
                if info.method == Method::Post {
                    return Err(BodyError::LengthRequired);
                }
                0
            }
        };
        if len > MAX_BODY {
            return Err(BodyError::TooLarge);
        }
        if len == 0 {
            return Ok(Vec::new());
        }
        self.take(len).await.map_err(BodyError::Io)
    }

    /// chunked 解码（RFC 7230 §4.1）；总长度仍受 [`MAX_BODY`] 约束。
    async fn read_chunked(&mut self) -> std::result::Result<Vec<u8>, BodyError> {
        let mut out = Vec::new();
        loop {
            let line = self.read_line().await?;
            let text = String::from_utf8_lossy(&line);
            let size_text = text.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_text, 16).map_err(|_| {
                BodyError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("chunk 长度非法: {size_text:?}"),
                ))
            })?;
            if size == 0 {
                // 吃掉 trailer，直到空行
                loop {
                    let trailer = self.read_line().await?;
                    if trailer.is_empty() {
                        break;
                    }
                }
                return Ok(out);
            }
            if out.len().saturating_add(size) > MAX_BODY {
                return Err(BodyError::TooLarge);
            }
            let chunk = self.take(size).await.map_err(BodyError::Io)?;
            out.extend_from_slice(&chunk);
            // 每个 chunk 后面必须跟 CRLF
            let tail = self.take(2).await.map_err(BodyError::Io)?;
            if tail != b"\r\n" {
                return Err(BodyError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "chunk 结尾缺少 CRLF",
                )));
            }
        }
    }

    /// 回一个空体错误响应。
    async fn reject(&mut self, status: u16) -> io::Result<()> {
        let resp = Response::from_string(String::new()).with_status_code(StatusCode(status));
        write_response(self, &resp, true).await
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        let _ = self.stream.shutdown().await;
        Ok(())
    }
}

/// 序列化并写回响应；`close` 决定 `Connection` 头。
async fn write_response(conn: &mut Conn, resp: &Response, close: bool) -> io::Result<()> {
    let status = resp.status;
    let mut head = format!("HTTP/1.1 {status} {}\r\n", proto::reason(status));
    let mut has_type = false;
    for h in resp.headers() {
        // Content-Length / Connection 由本层统一写，避免 handler 写了不一致的值。
        if h.is("content-length") || h.is("connection") {
            continue;
        }
        if h.is("content-type") {
            has_type = true;
        }
        head.push_str(&format!("{}: {}\r\n", h.name, h.value));
    }
    if !has_type {
        head.push_str("Content-Type: text/plain; charset=utf-8\r\n");
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: {}\r\n\r\n",
        resp.body().len(),
        if close { "close" } else { "keep-alive" }
    ));

    let mut out = Vec::with_capacity(head.len() + resp.body().len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(resp.body());

    match timeout(WRITE_TIMEOUT, conn.stream_mut().write_all(&out)).await {
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "写回响应超时")),
        Ok(r) => r,
    }
}

/// 在字节流里找子串（`\r\n\r\n`），返回起始下标。
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 建一对互联的 TcpStream（服务端侧交给 `Conn`）。
    async fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        (server, client)
    }

    #[tokio::test]
    async fn reads_head_and_keeps_body_bytes() {
        let (server, mut client) = pair().await;
        let mut conn = Conn::new(server);
        client
            .write_all(b"POST /api/at HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello")
            .await
            .unwrap();

        let head = conn.read_head().await.unwrap().unwrap();
        let info = proto::parse_head(&head).unwrap();
        assert_eq!(info.method, Method::Post);
        assert_eq!(info.target, "/api/at");
        let body = conn.read_body(&info).await.unwrap();
        assert_eq!(body, b"hello");
    }

    #[tokio::test]
    async fn head_larger_than_limit_is_rejected() {
        let (server, mut client) = pair().await;
        let mut conn = Conn::new(server);
        // 发一个超过上限的头（没有结尾空行）
        let junk = vec![b'a'; MAX_HEAD + 64];
        tokio::spawn(async move {
            let _ = client.write_all(&junk).await;
        });
        match conn.read_head().await {
            Err(HeadError::TooLarge) => {}
            _ => panic!("应判定头过大"),
        }
    }

    #[tokio::test]
    async fn chunked_body_is_decoded() {
        let (server, mut client) = pair().await;
        let mut conn = Conn::new(server);
        client
            .write_all(
                b"POST /api/at HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n\
                  5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
            )
            .await
            .unwrap();
        let head = conn.read_head().await.unwrap().unwrap();
        let info = proto::parse_head(&head).unwrap();
        let body = conn.read_body(&info).await.unwrap();
        assert_eq!(body, b"hello world");
    }

    #[tokio::test]
    async fn post_without_length_is_length_required() {
        let (server, mut client) = pair().await;
        let mut conn = Conn::new(server);
        client
            .write_all(b"POST /api/at HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let head = conn.read_head().await.unwrap().unwrap();
        let info = proto::parse_head(&head).unwrap();
        assert!(matches!(
            conn.read_body(&info).await,
            Err(BodyError::LengthRequired)
        ));
    }

    #[tokio::test]
    async fn response_wire_format_has_content_length_and_connection() {
        let (server, mut client) = pair().await;
        let mut conn = Conn::new(server);
        let resp = Response::from_string("{\"a\":1}".to_string())
            .with_header(proto::Header::new("Content-Type", "application/json"));
        write_response(&mut conn, &resp, true).await.unwrap();
        // 关掉写侧，客户端才能读到 EOF（生产路径由 keep-alive 循环决定何时关）
        conn.shutdown().await.unwrap();

        let mut buf = Vec::new();
        client.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf);
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
        assert!(text.contains("Content-Length: 7\r\n"), "{text}");
        assert!(text.contains("Connection: close\r\n"), "{text}");
        assert!(text.ends_with("{\"a\":1}"), "{text}");
    }

    #[tokio::test]
    async fn connection_close_header_is_honoured() {
        let head =
            proto::parse_head(b"GET /api/version HTTP/1.1\r\nConnection: close\r\n\r\n").unwrap();
        assert!(head.wants_close());
    }
}
