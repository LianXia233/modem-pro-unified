//! LuCI ↔ modemd 的进程内 ubus 桥（Rust/Tokio，替代 ucode `fs.popen(wget)`）。
//!
//! ## 为什么要有它
//!
//! LuCI 的 ucode 控制器没法直接 `fetch` 到 `127.0.0.1:9527`（跨源 + 会话 cookie
//! 带 `path=/cgi-bin/luci/`），旧实现是每个请求 fork 一次 `wget` 走回环 HTTP。
//! 那条链路既不是 Rust 也不是 Tokio：每个页面并发 6 个请求就是 6 个同步子进程，
//! 超时/错误只能靠 wget 退出码猜，还要为 loopback 端口维护一套配置解析。
//!
//! 现在后端在 ubusd 上注册 `modemd` 对象的 `request` 方法，ucode 控制器用
//! `require('ubus')` 在进程内直接调用。请求仍走同一套 [`super::router::handle`]
//! 与 handler，响应体原样包成 `{ "json": "<原始 JSON 文本>" }` 返回：
//! 不经过 blob 的 null 裁剪，保证 `{code,msg,data}` 信封与 HTTP 字节级一致。
//!
//! ## Tokio 模型
//!
//! ```text
//! ubus 专用线程（阻塞 poll + 收包）
//!   ├─ 收到 INVOKE → 校验参数 → 占在途名额 → tokio::runtime::Handle::spawn
//!   ├─ Tokio 任务：spawn_blocking(router::handle) → 等 oneshot 响应（总预算 150s）
//!   └─ 工作线程把结果经 mpsc 回传 → ubus 线程 reply_data + reply_status(OK)
//! ```
//!
//! 与 HTTP 路径共用同一套在途上限与超时口径；ubus 连接断开/ubusd 重启时
//! 线程按退避自动重连并重新注册对象，不阻塞主运行时与 HTTP 服务。

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use super::proto::{Header, Method, Request, Response};
use super::{router, AppState};

/// ubus 对象名（ucode：`conn.call('modemd', 'request', {...})`）。
pub const SERVICE_OBJECT: &str = "modemd";
/// 唯一对外的 ubus 方法名。
pub const METHOD_PROXY: &str = "request";

/// 请求路径上限（正常接口 < 256 字节，留余量挡畸形输入）。
const MAX_PATH: usize = 2048;
/// 请求体上限：与旧 ucode 代理保持一致（200 KiB）。
const MAX_BODY: usize = 200 * 1024;
/// 单个 ubus 参数 blob 的大小上限（比请求体多留字符串包装与属性开销）。
const MAX_BLOB: usize = MAX_BODY + 16 * 1024;
/// blob 嵌套深度上限：本方法参数只有 3 个顶层字符串字段。
const MAX_BLOB_DEPTH: u32 = 8;
/// 同时在途的业务请求上限（与 HTTP 路径的阻塞池配额同量级）。
const MAX_INFLIGHT: usize = 32;
/// 单个业务请求的总预算，与 HTTP `HANDLER_BUDGET` 一致。
const HANDLER_BUDGET: Duration = Duration::from_secs(150);
/// ubus 线程 poll 间隔：决定退出/重连的最长响应延迟。
const POLL_INTERVAL: Duration = Duration::from_millis(200);
/// 连接/注册阶段的读超时。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
/// 重连退避上下限。
const RECONNECT_MIN: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(5);
/// socket 路径环境变量（测试/多实例场景覆盖）。
const SOCKET_ENV: &str = "MODEMD_UBUS_SOCKET";

/// 参数校验后的代理请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyCall {
    pub method: Method,
    pub path: String,
    pub body: Vec<u8>,
}

/// 解析并校验 ubus 入参（`path` / `method` / `body` 三个字符串字段）。
///
/// 纯函数：不碰 socket、不碰状态，便于单测固定「哪些输入会被放行」。
pub fn parse_proxy_args(args: &Value) -> Result<ProxyCall, String> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "缺少 path 参数".to_string())?;
    if path.len() > MAX_PATH || !valid_api_path(path) {
        return Err("path 必须是以 /api/ 开头的合法接口路径".to_string());
    }
    let raw_method = args
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET");
    let method = match raw_method.trim().to_ascii_uppercase().as_str() {
        "GET" => Method::Get,
        "POST" => Method::Post,
        _ => return Err("method 只支持 GET / POST".to_string()),
    };
    let body = match method {
        Method::Post => {
            let text = args.get("body").and_then(Value::as_str).unwrap_or("");
            let text = if text.is_empty() { "{}" } else { text };
            if text.len() > MAX_BODY {
                return Err("请求体过大".to_string());
            }
            text.as_bytes().to_vec()
        }
        _ => Vec::new(),
    };
    Ok(ProxyCall {
        method,
        path: path.to_string(),
        body,
    })
}

/// 路径白名单：只放行 `/api/` 下常见 URL 字符，挡掉空白/引号/控制字符/`..`。
fn valid_api_path(path: &str) -> bool {
    if !path.starts_with("/api/") || path.contains("..") {
        return false;
    }
    path.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'/' | b'_' | b'.' | b',' | b'?' | b'=' | b'&' | b'%' | b':' | b'+' | b'~' | b'-'
            )
    })
}

/// 构造一个「本机回环」合成请求：与 HTTP 网关路径共用鉴权与路由。
fn build_request(call: ProxyCall, tx: tokio::sync::oneshot::Sender<Response>) -> Request {
    let mut headers = Vec::new();
    if call.method == Method::Post {
        headers.push(Header::new("Content-Type", "application/json"));
    }
    Request::new(
        call.method,
        call.path,
        headers,
        call.body,
        "127.0.0.1:0".parse().expect("loopback addr"),
        tx,
    )
}

/// 把一次路由响应压缩成 ubus 回包 JSON：`{"json":"<原始响应体>"}`。
///
/// 用原文字符串而不是 blob 对象，是为了不让 ubus blob 丢掉 JSON 里的 `null`
/// 字段（blob 的 `serialize_none` 直接跳过），前端契约必须逐字节不变。
fn envelope_from_response(resp: &Response) -> Value {
    let body = String::from_utf8_lossy(resp.body()).to_string();
    json!({ "json": body })
}

/// 桥接层自身失败时的统一 JSON 信封（与 HTTP `response::fail` 同形）。
fn error_envelope(msg: &str) -> Value {
    json!({ "json": json!({ "code": -1, "data": null, "msg": msg }).to_string() })
}

/// 在途计数：ubus 收包线程同步判断满员，满了立即回结构化错误。
#[derive(Default)]
struct Inflight(AtomicUsize);

struct InflightGuard(Arc<Inflight>);

impl Inflight {
    fn try_enter(self: &Arc<Self>) -> Option<InflightGuard> {
        let mut cur = self.0.load(Ordering::Acquire);
        loop {
            if cur >= MAX_INFLIGHT {
                return None;
            }
            match self.0.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(InflightGuard(self.clone())),
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0 .0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 后台 ubus 桥线程句柄。
pub struct UbusBridge {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl UbusBridge {
    /// 启动 ubus 桥线程；ubusd 不可用时会自动退避重试，不影响 HTTP 服务。
    pub fn start(state: Arc<AppState>, shutdown: watch::Receiver<bool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let runtime = tokio::runtime::Handle::current();
        let join = std::thread::Builder::new()
            .name("modemd-ubus".to_string())
            .spawn(move || {
                let mut backoff = Backoff::default();
                let mut warned = false;
                let mut logged_registered = false;
                while !stop2.load(Ordering::Acquire) && !*shutdown.borrow() {
                    let Some(path) = socket_path() else {
                        if !warned {
                            log::warn!(
                                "ubus 桥未启动：未找到 ubusd socket（可用 {SOCKET_ENV} 指定路径），LuCI 代理将不可用"
                            );
                            warned = true;
                        }
                        wait_interruptible(RECONNECT_MAX, &stop2, &shutdown);
                        continue;
                    };
                    match connect_and_register(&path) {
                        Ok((conn, object_id)) => {
                            warned = false;
                            logged_registered = true;
                            backoff.reset();
                            log::info!("ubus 桥已注册：{SERVICE_OBJECT}.{METHOD_PROXY}（{}）", path.display());
                            if let Err(e) = serve_connection(
                                conn,
                                object_id,
                                &state,
                                &runtime,
                                &stop2,
                                &shutdown,
                            ) {
                                if !stop2.load(Ordering::Acquire) && !*shutdown.borrow() {
                                    log::warn!("ubus 桥连接中断: {e}，稍后自动重连");
                                }
                            }
                        }
                        Err(e) => {
                            if !logged_registered || !warned {
                                log::debug!("ubus 桥连接失败（{}）: {e}", path.display());
                            }
                            warned = true;
                        }
                    }
                    wait_interruptible(backoff.next_delay(), &stop2, &shutdown);
                }
                log::debug!("ubus 桥线程已退出");
            })
            .ok();
        if join.is_none() {
            log::warn!("创建 ubus 桥线程失败，LuCI 代理将不可用");
        }
        Self { stop, join }
    }

    /// 通知线程退出并等待其结束（最多一个 poll/握手超时窗口）。
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for UbusBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// 指数退避（500ms → 5s）。
struct Backoff {
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self { next: RECONNECT_MIN }
    }
}

impl Backoff {
    fn next_delay(&mut self) -> Duration {
        let d = self.next;
        self.next = (self.next * 2).min(RECONNECT_MAX);
        d
    }

    fn reset(&mut self) {
        self.next = RECONNECT_MIN;
    }
}

/// ubusd socket 路径：环境变量优先，其次两个标准位置。
fn socket_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var(SOCKET_ENV) {
        let p = p.trim();
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    ["/var/run/ubus/ubus.sock", "/var/run/ubus.sock"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
}

fn method_specs() -> [ubus::MethodSpec<'static>; 1] {
    use ubus::BlobMsgType;
    [ubus::MethodSpec {
        name: METHOD_PROXY,
        policy: &[
            ("path", BlobMsgType::STRING),
            ("method", BlobMsgType::STRING),
            ("body", BlobMsgType::STRING),
        ],
    }]
}

/// 连接 ubusd 并注册 `modemd` 对象，返回连接与注册得到的对象 id。
fn connect_and_register(
    path: &std::path::Path,
) -> Result<(ubus::Connection<UnixStream>, u32), String> {
    let stream = UnixStream::connect(path).map_err(|e| format!("连接失败: {e}"))?;
    stream
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(|e| format!("设置读超时失败: {e}"))?;
    stream
        .set_write_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(|e| format!("设置写超时失败: {e}"))?;
    let mut conn = ubus::Connection::new(stream).map_err(|e| format!("握手失败: {e}"))?;
    let _ = conn.set_timeout(Some(HANDSHAKE_TIMEOUT));
    let methods = method_specs();
    let spec = ubus::ObjectSpec {
        path: Some(SERVICE_OBJECT),
        methods: &methods,
    };
    let registered = conn
        .add_object(&spec)
        .map_err(|e| format!("注册对象失败: {e}"))?;
    Ok((conn, registered.id))
}

/// 一条连接上的收包/回包循环；返回 `Ok(())` 表示正常退出，`Err` 需重连。
fn serve_connection(
    mut conn: ubus::Connection<UnixStream>,
    object_id: u32,
    state: &Arc<AppState>,
    runtime: &tokio::runtime::Handle,
    stop: &AtomicBool,
    shutdown: &watch::Receiver<bool>,
) -> Result<(), String> {
    use ubus::UbusStatus;

    let (reply_tx, mut reply_rx) = mpsc::unbounded_channel::<Reply>();
    let inflight = Arc::new(Inflight::default());
    let generation: u64 = 1;

    loop {
        if stop.load(Ordering::Acquire) || *shutdown.borrow() {
            return Ok(());
        }
        // 先回已完成的结果，避免业务快时在通道里积压。
        while let Ok(reply) = reply_rx.try_recv() {
            if reply.generation == generation {
                send_reply(&mut conn, object_id, reply)?;
            }
        }
        if !poll_readable(&conn, POLL_INTERVAL)? {
            continue;
        }
        let message = match conn.next_message() {
            Ok(m) => m,
            Err(e) => return Err(format!("读取 ubus 消息失败: {e}")),
        };
        let header = message.header;
        match header.cmd_type {
            ubus::UbusCmdType::PING => {
                conn.reply_status(header, object_id, UbusStatus::OK)
                    .map_err(|e| format!("回 PING 失败: {e}"))?;
            }
            ubus::UbusCmdType::INVOKE => {
                let parsed_attrs = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut target_obj = None;
                    let mut method = None;
                    let mut data: Vec<u8> = Vec::new();
                    let mut no_reply = false;
                    for attr in ubus::BlobIter::<ubus::UbusMsgAttr>::new(message.blob.data) {
                        match attr {
                            ubus::UbusMsgAttr::ObjId(id) => target_obj = Some(id),
                            ubus::UbusMsgAttr::Method(m) => method = Some(m),
                            ubus::UbusMsgAttr::Data(d) => data = d.to_vec(),
                            ubus::UbusMsgAttr::NoReply(v) => no_reply = v,
                            _ => {}
                        }
                    }
                    (target_obj, method, data, no_reply)
                }));
                let Ok((target_obj, method, data, no_reply)) = parsed_attrs else {
                    continue;
                };
                if target_obj != Some(object_id) {
                    continue;
                }
                let method = method.unwrap_or_default();
                if method != METHOD_PROXY {
                    if !no_reply {
                        let payload = ubus::to_blob(&error_envelope("未知的 ubus 方法"))
                            .unwrap_or_default();
                        let _ = conn.reply_data(header, object_id, &payload);
                        let _ = conn.reply_status(header, object_id, UbusStatus::OK);
                    }
                    continue;
                }
                if data.len() > MAX_BLOB {
                    if !no_reply {
                        let payload = ubus::to_blob(&error_envelope("ubus 参数过大"))
                            .unwrap_or_default();
                        let _ = conn.reply_data(header, object_id, &payload);
                        let _ = conn.reply_status(header, object_id, UbusStatus::OK);
                    }
                    continue;
                }
                dispatch(
                    state,
                    runtime,
                    generation,
                    header,
                    data,
                    if no_reply { None } else { Some(reply_tx.clone()) },
                    &inflight,
                );
            }
            _ => {}
        }
    }
}

struct Reply {
    generation: u64,
    header: ubus::UbusMsgHeader,
    data: Vec<u8>,
}

fn dispatch(
    state: &Arc<AppState>,
    runtime: &tokio::runtime::Handle,
    generation: u64,
    header: ubus::UbusMsgHeader,
    data: Vec<u8>,
    reply_tx: Option<mpsc::UnboundedSender<Reply>>,
    inflight: &Arc<Inflight>,
) {
    let Some(guard) = inflight.try_enter() else {
        if let Some(tx) = reply_tx {
            let payload = ubus::to_blob(&error_envelope("ubus 服务繁忙，请稍后重试"))
                .unwrap_or_default();
            let _ = tx.send(Reply {
                generation,
                header,
                data: payload,
            });
        }
        return;
    };
    let state = state.clone();
    runtime.spawn(async move {
        let _guard = guard;
        let outcome = handle_proxy(&state, &data).await;
        let payload = match outcome {
            Ok((env, _status)) => ubus::to_blob(&env).unwrap_or_default(),
            Err(msg) => ubus::to_blob(&error_envelope(&msg)).unwrap_or_default(),
        };
        if let Some(tx) = reply_tx {
            let _ = tx.send(Reply {
                generation,
                header,
                data: payload,
            });
        }
    });
}

/// 解析 ubus 参数并调用路由；返回编码好原文的 ubus 回包对象。
async fn handle_proxy(state: &Arc<AppState>, data: &[u8]) -> Result<(Value, u16), String> {
    let args = decode_args(data)?;
    let call = parse_proxy_args(&args)?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let req = build_request(call, tx);
    let state2 = state.clone();
    let join = tokio::task::spawn_blocking(move || router::handle(req, state2));
    let result = tokio::time::timeout(HANDLER_BUDGET, rx).await;
    match result {
        Ok(Ok(resp)) => Ok((envelope_from_response(&resp), resp.status())),
        Ok(Err(_)) => {
            // handler 没回执：把 join 结果带出来便于日志定位。
            let detail = match join.await {
                Ok(Err(e)) => format!("handler 失败：{e}"),
                _ => "handler 未返回响应".to_string(),
            };
            Err(detail)
        }
        Err(_) => Err("请求处理超时".to_string()),
    }
}

/// 解码 ubus blob 参数为 JSON，并限制嵌套深度（防畸形报文递归爆栈）。
fn decode_args(data: &[u8]) -> Result<Value, String> {
    if data.is_empty() {
        return Ok(json!({}));
    }
    // ubus crate 对截断/损坏 blob 会内部 assert 型 panic（debug 构建）。
    // 参数来自 ubus 客户端，必须兜成 Err，不能拖垮 bridge 线程。
    let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        check_blob_depth(data, 1)?;
        serde_json::to_value(ubus::BlobTable(data))
            .map_err(|e| format!("解析 ubus 参数失败: {e}"))
    }));
    match parsed {
        Ok(res) => res,
        Err(_) => Err("解析 ubus 参数失败: blob 载荷损坏".to_string()),
    }
}

fn check_blob_depth(mut data: &[u8], depth: u32) -> Result<(), String> {
    if depth > MAX_BLOB_DEPTH {
        return Err("ubus 参数嵌套过深".to_string());
    }
    while !data.is_empty() {
        let blob = ubus::Blob::from_bytes(data).map_err(|e| format!("ubus 参数损坏: {e}"))?;
        let tag = blob.tag;
        let (_, payload) = blob
            .into_named_payload()
            .map_err(|e| format!("ubus 参数损坏: {e}"))?;
        let raw: &[u8] = payload.into();
        if matches!(
            ubus::BlobMsgType::from(tag.id()),
            ubus::BlobMsgType::TABLE | ubus::BlobMsgType::ARRAY
        ) {
            check_blob_depth(raw, depth + 1)?;
        }
        let advance = tag.size() + ubus::BlobTag::align_padding(tag.size());
        if advance == 0 {
            return Err("ubus 参数帧格式不受支持".to_string());
        }
        data = &data[advance.min(data.len())..];
    }
    Ok(())
}

fn send_reply(
    conn: &mut ubus::Connection<UnixStream>,
    object_id: u32,
    reply: Reply,
) -> Result<(), String> {
    conn.reply_data(reply.header, object_id, &reply.data)
        .map_err(|e| format!("发送 ubus 数据失败: {e}"))?;
    conn.reply_status(reply.header, object_id, ubus::UbusStatus::OK)
        .map_err(|e| format!("发送 ubus 状态失败: {e}"))?;
    Ok(())
}

/// 等待 socket 可读（poll），避免阻塞 read 无法响应退出/重连。
fn poll_readable(conn: &ubus::Connection<UnixStream>, timeout: Duration) -> Result<bool, String> {
    let mut fd = libc::pollfd {
        fd: conn.io().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX).max(1);
    let rc = unsafe { libc::poll(&mut fd, 1, ms) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(format!("poll ubus socket 失败: {err}"));
    }
    if rc == 0 {
        return Ok(false);
    }
    if fd.revents & libc::POLLIN != 0 {
        return Ok(true);
    }
    if fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        return Err("ubus socket 已断开".to_string());
    }
    Ok(false)
}

/// 可中断等待：退出信号/停止标志置位后 100ms 内返回。
fn wait_interruptible(
    total: Duration,
    stop: &AtomicBool,
    shutdown: &watch::Receiver<bool>,
) {
    let deadline = Instant::now() + total;
    while Instant::now() < deadline {
        if stop.load(Ordering::Acquire) || *shutdown.borrow() {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_accepts_get_and_post() {
        let get = parse_proxy_args(&json!({
            "path": "/api/snapshot?modem_id=0",
            "method": "get",
            "body": ""
        }))
        .expect("GET 应放行");
        assert_eq!(get.method, Method::Get);
        assert_eq!(get.path, "/api/snapshot?modem_id=0");
        assert!(get.body.is_empty());

        let post = parse_proxy_args(&json!({
            "path": "/api/sms/send",
            "method": "POST",
            "body": "{\"phone\":\"10086\"}"
        }))
        .expect("POST 应放行");
        assert_eq!(post.method, Method::Post);
        assert_eq!(post.body, b"{\"phone\":\"10086\"}");
    }

    #[test]
    fn parse_args_defaults_post_body_to_empty_object() {
        let post = parse_proxy_args(&json!({"path": "/api/tasks", "method": "POST"}))
            .expect("缺省 body 应是 {}");
        assert_eq!(post.body, b"{}");
    }

    #[test]
    fn parse_args_rejects_bad_path_and_method() {
        for args in [
            json!({"path": "/etc/passwd", "method": "GET"}),
            json!({"path": "/api/../ubus", "method": "GET"}),
            json!({"path": "/api/x y", "method": "GET"}),
            json!({"path": "/api/x\n", "method": "GET"}),
            json!({"path": "/api/x", "method": "DELETE"}),
            json!({"method": "GET"}),
        ] {
            assert!(parse_proxy_args(&args).is_err(), "应拒绝: {args}");
        }
    }

    #[test]
    fn parse_args_rejects_oversize_body() {
        let big = "x".repeat(MAX_BODY + 1);
        let args = json!({"path": "/api/at", "method": "POST", "body": big});
        assert!(parse_proxy_args(&args).is_err());
    }

    #[test]
    fn envelope_keeps_null_fields() {
        let resp = Response::from_string(
            r#"{"code":-1,"data":null,"msg":"短信已加锁"}"#.to_string(),
        );
        let env = envelope_from_response(&resp);
        assert_eq!(
            env["json"],
            r#"{"code":-1,"data":null,"msg":"短信已加锁"}"#
        );
        let encoded = ubus::to_blob(&env).expect("blob 编码");
        let decoded: serde_json::Value =
            serde_json::to_value(ubus::BlobTable(&encoded)).expect("blob 解码");
        // 顶层只有 json 字符串一个字段，null 字段在字符串内部，不受 blob null 裁剪影响。
        assert_eq!(decoded["json"], env["json"]);
    }

    #[test]
    fn decode_args_reads_three_string_fields() {
        let blob = ubus::to_blob(&json!({
            "path": "/api/version",
            "method": "GET",
            "body": ""
        }))
        .expect("编码");
        let value = decode_args(&blob).expect("解码");
        assert_eq!(value["path"], "/api/version");
        assert_eq!(value["method"], "GET");
    }

    #[test]
    fn decode_args_rejects_garbage() {
        assert!(decode_args(&[0xff, 0x00, 0x12]).is_err());
    }
}
