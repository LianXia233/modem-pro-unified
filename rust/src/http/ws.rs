//! 同端口 WebSocket 推送（`/ws`、`/display/ws`），Tokio 原生实现。
//!
//! ## 结构
//!
//! ```text
//! HTTP 连接任务（server.rs）
//!   └─ ws::serve(stream, leftover, head, state, loopback)
//!        ├─ 握手：Sec-WebSocket-Accept = base64(sha1(key + GUID))
//!        ├─ 读 task：解析客户端帧（ping/pong/close/文本指令）
//!        ├─ 写 task：从 mpsc 取帧写回（广播 / pong / 心跳 ping）
//!        └─ 注册进 WsHub（广播时只做 try_send，绝不阻塞业务线程）
//! ```
//!
//! ## 为什么用 mpsc 而不是「广播时直接写 socket」
//!
//! 旧实现把 `TcpStream` 包在 `Mutex` 里，广播线程（后台采样、AT handler）会
//! 同步 `write_all`。一台客户端 TCP 零窗口，整条采样循环就被拖住；多个死连接
//! 还会让每次广播都累计一个写超时。现在：
//!
//! - 广播方只 `try_send` 一次（有界通道，满了就丢这条推送并回收客户端）；
//! - 真正的写由每条连接自己的 task 完成，慢客户端只影响它自己；
//! - 业务线程（包括阻塞池里的 handler）永远不会因为 WS 写而卡住。
//!
//! ## 语义保持不变
//!
//! - 消息统一为 `{type, modem_id?, data}`；
//! - 客户端握手后可发 `{action:"snapshot"}` 索要初始快照；
//! - 屏端（`/display/ws`）是被动只读连接，不算「有人在看」；
//! - 占串口的指令（读/删短信、切模式、发短信）一律 `spawn_blocking`，
//!   绝不阻塞读 task（否则心跳与推送会一起停）。

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use crate::error::{msg, Result};

use super::auth;
use super::proto::{HeadInfo, Request as HttpRequest};
use super::{request, AppState};

/// 屏端（display）固定握手 key。
pub const DISPLAY_KEY: &str = "h29k-tft-9f3c1a7b";

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_FRAME: usize = 1 << 20;
/// 每条连接的发送队列深度：满了就丢弃该客户端（慢客户端不能拖累广播方）。
const OUT_QUEUE: usize = 64;
/// 半开连接回收：空闲这么久就发一次服务端 ping。
const IDLE_PING: Duration = Duration::from_secs(30);
/// 连续这么多次 ping 都没有任何上行数据，判对端已死。
const IDLE_MISSES: u32 = 4;

/// 发往某条连接的一帧。
#[derive(Debug)]
enum WsOut {
    Text(String),
    Pong(Vec<u8>),
    Ping,
}

/// 一个已建立的 WebSocket 连接（对外只暴露「投递」能力）。
pub struct WsClient {
    pub id: u64,
    /// 屏端（`/display/ws`）：被动连接，只读缓存，不算「有人在看」。
    ///
    /// 那块屏 7x24 在线，不能因为它就让模组每秒被问一遍 —— 周期推送循环
    /// 据此跳过（见 [`WsHub::active_count`]）。
    pub display: bool,
    tx: mpsc::Sender<WsOut>,
}

impl WsClient {
    /// 发送一帧文本。
    pub fn send_text(&self, text: &str) -> Result<()> {
        self.tx
            .try_send(WsOut::Text(text.to_string()))
            .map_err(|e| msg(format!("WebSocket 发送队列不可用: {e}")))
    }

    /// 发送一条标准事件 `{type, modem_id?, data}`。
    pub fn send_event(&self, msg_type: &str, modem_id: Option<u32>, data: Value) -> Result<()> {
        let mut obj = json!({ "type": msg_type, "data": data });
        if let Some(id) = modem_id {
            obj["modem_id"] = json!(id);
        }
        self.send_text(&obj.to_string())
    }

    fn ping(&self) {
        let _ = self.tx.try_send(WsOut::Ping);
    }

    fn pong(&self, payload: &[u8]) {
        let _ = self.tx.try_send(WsOut::Pong(payload.to_vec()));
    }
}

/// 推送中枢：登记所有在线连接并广播。
pub struct WsHub {
    next_id: AtomicU64,
    clients: Mutex<Vec<Arc<WsClient>>>,
}

impl WsHub {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            clients: Mutex::new(Vec::new()),
        }
    }

    /// 在线连接数（含屏端被动连接）。
    pub fn client_count(&self) -> usize {
        self.lock().len()
    }

    /// 在线**主动**客户端数（不含屏端这类被动只读连接）。
    ///
    /// 周期推送循环用它决定要不要发 AT：只有屏挂着时一个 AT 都不发
    /// （屏拿的就是现有缓存）；想让没人看网页时也保持刷新，靠
    /// `change_interval` 后台采样（见 `http/loops.rs`）。
    pub fn active_count(&self) -> usize {
        self.lock().iter().filter(|c| !c.display).count()
    }

    /// 广播一条事件；发送队列满/已关闭的连接**立刻回收**。
    ///
    /// 这个方法可能从阻塞池线程调用（handler/后台采样），因此只做
    /// `try_send`（同步、非阻塞），不 `.await`。
    pub fn broadcast(&self, msg_type: &str, modem_id: Option<u32>, data: Value) {
        let mut obj = json!({ "type": msg_type, "data": data });
        if let Some(id) = modem_id {
            obj["modem_id"] = json!(id);
        }
        let text = obj.to_string();

        let clients: Vec<Arc<WsClient>> = self.lock().clone();
        let mut dead = Vec::new();
        for client in clients {
            if client.tx.try_send(WsOut::Text(text.clone())).is_err() {
                dead.push(client.id);
            }
        }
        if !dead.is_empty() {
            let mut guard = self.lock();
            guard.retain(|c| {
                if dead.contains(&c.id) {
                    log::warn!("WebSocket 客户端 {} 发送失败/队列已满，回收连接", c.id);
                    false
                } else {
                    true
                }
            });
        }
    }

    fn register(&self, display: bool) -> (Arc<WsClient>, mpsc::Receiver<WsOut>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(OUT_QUEUE);
        let client = Arc::new(WsClient { id, display, tx });
        self.lock().push(client.clone());
        (client, rx)
    }

    fn unregister(&self, id: u64) {
        self.lock().retain(|c| c.id != id);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Arc<WsClient>>> {
        self.clients.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Default for WsHub {
    fn default() -> Self {
        Self::new()
    }
}

/// 完成握手并进入读/写循环（直到连接关闭）。
pub async fn serve(
    stream: TcpStream,
    leftover: Vec<u8>,
    head: HeadInfo,
    state: Arc<AppState>,
    loopback: bool,
) -> Result<()> {
    let target = head.target.clone();
    let path = request::path_of(&target);
    let query = request::parse_query(&target);
    let display = path == "/display/ws";

    if display {
        if query.get("key").map(String::as_str) != Some(DISPLAY_KEY) {
            return deny(stream).await;
        }
    } else if !authorized(&state, &head, &query, loopback) {
        return deny(stream).await;
    }

    let Some(key) = head.header("sec-websocket-key").map(str::to_string) else {
        return deny(stream).await;
    };

    let mut stream = stream;
    let _ = stream.set_nodelay(true);
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {}\r\n\r\n",
        accept_key(&key)
    );
    stream.write_all(response.as_bytes()).await?;

    let (client, rx) = state.ws.register(display);
    log::info!("WebSocket 已连接: {path} (id={})", client.id);

    let (reader, writer) = stream.into_split();
    let writer_task = spawn_writer(writer, rx);
    let result = pump(reader, leftover, &client, &state).await;

    state.ws.unregister(client.id);
    writer_task.abort();
    log::info!("WebSocket 已断开: id={}", client.id);
    result
}

/// 写 task：串行化该连接的所有出站帧。
fn spawn_writer(mut writer: OwnedWriteHalf, mut rx: mpsc::Receiver<WsOut>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(out) = rx.recv().await {
            let sent = match &out {
                WsOut::Text(text) => write_frame(&mut writer, 0x1, text.as_bytes()).await,
                WsOut::Pong(payload) => write_frame(&mut writer, 0xA, payload).await,
                WsOut::Ping => write_frame(&mut writer, 0x9, b"").await,
            };
            if sent.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    })
}

/// 读循环：解析客户端帧、处理指令、维护心跳。
async fn pump(
    mut reader: OwnedReadHalf,
    mut buf: Vec<u8>,
    client: &Arc<WsClient>,
    state: &Arc<AppState>,
) -> Result<()> {
    let mut idle = 0u32;
    let mut ping = tokio::time::interval(IDLE_PING);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // interval 的第一拍是立即触发的，先消费掉，避免刚连上就计一次「无上行」。
    ping.tick().await;

    loop {
        tokio::select! {
            _ = ping.tick(), if !client.display => {
                idle += 1;
                if idle >= IDLE_MISSES {
                    log::info!("WebSocket 空闲超时，回收连接 id={}", client.id);
                    return Ok(());
                }
                client.ping();
            }
            frame = read_frame(&mut reader, &mut buf) => {
                // 任何完整帧（含 pong）都算「对端还活着」
                idle = 0;
                match frame? {
                    None => return Ok(()),
                    Some((0x8, _)) => return Ok(()),
                    Some((0x9, payload)) => client.pong(&payload),
                    Some((0x1, payload)) => {
                        let text = String::from_utf8_lossy(&payload);
                        handle_text(client, state, text.trim());
                    }
                    Some(_) => {}
                }
            }
        }
    }
}

fn handle_text(client: &Arc<WsClient>, state: &Arc<AppState>, text: &str) {
    let cmd: WsCommand = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return,
    };
    match cmd.action.as_str() {
        "snapshot" => snapshot(client, state),
        "ping" => {
            let _ = client.send_text("{\"type\":\"pong\"}");
        }
        // ⚠️ 下面几个都要占串口（发短信要等提示符、切模式要等回读），
        //    一律丢到阻塞池：WS 读 task 卡住会让这一路的心跳与推送全停。
        "sms_read" => {
            if crate::http::smsauth::deny_token(state, &cmd.token) {
                log::warn!("屏端读短信被短信锁拒绝（缺少/错误 sms_token）");
                return;
            }
            let Some(idx) = parse_index(&cmd.index) else {
                return;
            };
            with_modem_async(state, cmd.modem_id, "sms_read", move |modem, state| {
                if let Err(e) = modem.mark_sms_read(&idx.to_string()) {
                    log::warn!("标记短信已读失败（模组 {}）: {e}", modem.id);
                    return;
                }
                // 状态变了 ⇒ 重读一遍：列表 / 条数 / 未读角标一起回落
                refresh_and_push_sms(&state, &modem);
            });
        }
        "sms_delete" => {
            if crate::http::smsauth::deny_token(state, &cmd.token) {
                log::warn!("屏端删短信被短信锁拒绝（缺少/错误 sms_token）");
                return;
            }
            let Some(idx) = parse_index(&cmd.index) else {
                return;
            };
            with_modem_async(state, cmd.modem_id, "sms_delete", move |modem, state| {
                if let Err(e) = modem.delete_sms(&idx.to_string()) {
                    log::warn!("屏端删除短信失败（模组 {}）: {e}", modem.id);
                    return;
                }
                refresh_and_push_sms(&state, &modem);
            });
        }
        "mode_get" => {
            with_modem_async(state, cmd.modem_id, "mode_get", move |modem, state| {
                super::push::push_mode(&state, &modem, String::new());
            });
        }
        "mode_set" => {
            let value = cmd.value.trim().to_string();
            if value.is_empty() {
                return;
            }
            with_modem_async(state, cmd.modem_id, "mode_set", move |modem, state| {
                // 下发 + 回读确认都在 set_mode_pref 里（模组异步生效，可能占串口几秒）
                let msg = match modem.set_mode_pref(&value) {
                    Ok(pref) => format!("已切换到 {}", pref.value_text),
                    Err(e) => format!("设置失败：{e}"),
                };
                super::push::push_mode(&state, &modem, msg);
            });
        }
        "sms_send" => {
            if crate::http::smsauth::deny_token(state, &cmd.token) {
                log::warn!("屏端发短信被短信锁拒绝（缺少/错误 sms_token）");
                return;
            }
            let number = cmd.number.trim().to_string();
            let text = cmd.text.clone();
            with_modem_async(state, cmd.modem_id, "sms_send", move |modem, state| {
                let err = modem.send_sms(&number, &text).err().map(|e| e.to_string());
                super::push::push_sendsms(&state, &modem, &number, &text, err);
            });
        }
        "net_get" => {
            // 屏端是 Passive（不算"有人在看"），没人开网页时网络缓存是冷的，
            // 运营商名会一直空着 ⇒ 屏幕得自己开口要一次。
            with_modem_async(state, cmd.modem_id, "net_get", move |modem, state| {
                super::push::push_network(&state, &modem);
            });
        }
        _ => {}
    }
}

/// 客户端 → 服务端的指令（快照 / 短信已读 / 删短信 / 组网模式 / 发短信 / 网络状态）。
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct WsCommand {
    action: String,
    modem_id: u32,
    /// 短信的**存储位置**（不是列表下标——列表按时间倒序排）
    index: String,
    /// mode_set 的取值（语义档位 LTE / NR5G / LTE:NR5G）
    value: String,
    /// sms_send 的目标号码与正文
    number: String,
    text: String,
    /// 短信锁 token（启用 `[sms] sms_password` 时短信指令必须携带）
    token: String,
}

/// 取指令的目标模组（不存在就静默忽略：屏端可能还在连老 id）。
fn modem_of(state: &AppState, id: u32) -> Option<Arc<crate::modem::model::Modem>> {
    state.mgr.get(id)
}

/// 同时在跑的 WS 占串口指令上限：屏端连点 / 多客户端重复下发时，
/// 不能无限起任务再一起排 AT 队（D-C-8）。
const MAX_CMD_TASKS: usize = 8;

fn cmd_inflight() -> &'static Mutex<HashSet<(u32, &'static str)>> {
    static SET: OnceLock<Mutex<HashSet<(u32, &'static str)>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

fn cmd_running() -> &'static AtomicUsize {
    static N: AtomicUsize = AtomicUsize::new(0);
    &N
}

/// 指令配额守卫：任务结束（含 panic）才归还「在途」标记与计数。
struct CmdSlot {
    key: (u32, &'static str),
}

impl Drop for CmdSlot {
    fn drop(&mut self) {
        if let Ok(mut set) = cmd_inflight().lock() {
            set.remove(&self.key);
        }
        cmd_running().fetch_sub(1, Ordering::SeqCst);
    }
}

/// WS 指令的公共骨架：取模组 → 去重 → 丢进阻塞池干活。
///
/// 六个占串口的指令（sms_read / sms_delete / mode_get / mode_set / sms_send /
/// net_get）都是这个形状。抽出来是为了让「取不到模组就静默返回」与
/// 「必须离开 WS 读 task」这两条口径各自只有一处 —— 分叉一次，
/// 某个指令就会在读 task 里同步占串口，把这一路的心跳与推送全卡住。
fn with_modem_async<F>(state: &Arc<AppState>, id: u32, action: &'static str, f: F)
where
    F: FnOnce(Arc<crate::modem::model::Modem>, Arc<AppState>) + Send + 'static,
{
    let Some(modem) = modem_of(state, id) else {
        return;
    };
    let key = (id, action);
    {
        let Ok(mut set) = cmd_inflight().lock() else {
            return;
        };
        if !set.insert(key) {
            log::debug!("WS 指令 {action}（模组 {id}）已在执行，忽略重复请求");
            return;
        }
    }
    if cmd_running().fetch_add(1, Ordering::SeqCst) >= MAX_CMD_TASKS {
        cmd_running().fetch_sub(1, Ordering::SeqCst);
        if let Ok(mut set) = cmd_inflight().lock() {
            set.remove(&key);
        }
        log::warn!("WS 指令并发已达 {MAX_CMD_TASKS}，丢弃 {action}（模组 {id}）");
        return;
    }
    let slot = CmdSlot { key };
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        f(modem, state);
    });
}

/// 屏端给的短信存储位置（只认非负整数；空 / 带空格等都当无效）。
fn parse_index(raw: &str) -> Option<u32> {
    let t = raw.trim();
    if t.is_empty() || !t.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    t.parse().ok()
}

/// 重读短信并推送（列表带正文 → 过密码闸门；角标只有数字 → 人人可收）。
fn refresh_and_push_sms(state: &AppState, modem: &crate::modem::model::Modem) {
    match modem.read_sms() {
        Ok(list) => super::push::push_sms(state, modem, &list),
        Err(e) => log::warn!("重读短信失败（模组 {}）: {e}", modem.id),
    }
    super::push::push_smscount(state, modem);
}

fn snapshot(client: &Arc<WsClient>, state: &Arc<AppState>) {
    let modems = serde_json::to_value(state.mgr.list()).unwrap_or(Value::Null);
    let _ = client.send_event("modems", None, modems);
}

/// 「跟随 LuCI 登录」在 WS 侧的同款闸门。
///
/// 与 HTTP 侧 [`super::auth::is_authorized`] 的差异只有两点，均有意的：
/// 没有放行名单（升级连接本身不承载业务路径，放行名单按路径分流在这里无意义）；
/// 本机判定用 TCP 对端地址（真实连接，不经任何代理）。
/// 会话校验本身共用 [`super::auth::session_valid`]，防止两边漂移。
fn authorized(
    state: &AppState,
    head: &HeadInfo,
    query: &HashMap<String, String>,
    loopback: bool,
) -> bool {
    if !state.cfg.require_luci_login() {
        return true;
    }
    if loopback {
        return true;
    }
    let sid = cookie(head, auth::SESSION_COOKIE).or_else(|| query.get("luci_sid").cloned());
    match sid {
        None => false,
        Some(sid) => auth::session_valid(state, &sid, "本次 WebSocket 连接"),
    }
}

async fn deny(mut stream: TcpStream) -> Result<()> {
    let _ = stream
        .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await;
    let _ = stream.shutdown().await;
    Ok(())
}

/// `Sec-WebSocket-Accept` = base64(sha1(key + GUID))。
fn accept_key(key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(GUID.as_bytes());
    STANDARD.encode(hasher.finalize())
}

/// 读一帧；返回 `Ok(None)` 表示对端正常关闭。
///
/// `buf` 是该连接的读缓冲（含握手时多读到的字节），跨调用保留 ——
/// 因此 `select!` 取消读 future 不会丢数据（只在完整帧读完后才 `drain`）。
async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> Result<Option<(u8, Vec<u8>)>> {
    let head = match read_n(reader, buf, 2).await {
        Ok(h) => h,
        Err(e) if is_eof(&e) => return Ok(None),
        Err(e) => return Err(msg(format!("读取 WebSocket 帧失败: {e}"))),
    };

    let opcode = head[0] & 0x0f;
    let masked = head[1] & 0x80 != 0;
    let mut len = (head[1] & 0x7f) as usize;
    match len {
        126 => {
            let ext = read_n(reader, buf, 2)
                .await
                .map_err(|e| msg(format!("读取 WebSocket 扩展长度失败: {e}")))?;
            len = u16::from_be_bytes([ext[0], ext[1]]) as usize;
        }
        127 => {
            let ext = read_n(reader, buf, 8)
                .await
                .map_err(|e| msg(format!("读取 WebSocket 扩展长度失败: {e}")))?;
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&ext);
            len = u64::from_be_bytes(raw) as usize;
        }
        _ => {}
    }
    if len > MAX_FRAME {
        return Err(msg("WebSocket 帧超出上限"));
    }

    let mask = if masked {
        Some(
            read_n(reader, buf, 4)
                .await
                .map_err(|e| msg(format!("读取 WebSocket mask 失败: {e}")))?,
        )
    } else {
        None
    };

    let mut payload = if len == 0 {
        Vec::new()
    } else {
        read_n(reader, buf, len)
            .await
            .map_err(|e| msg(format!("读取 WebSocket 载荷失败: {e}")))?
    };
    if let Some(mask) = mask {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i & 3];
        }
    }
    Ok(Some((opcode, payload)))
}

async fn read_n<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    n: usize,
) -> io::Result<Vec<u8>> {
    while buf.len() < n {
        let mut tmp = [0u8; 4096];
        let k = reader.read(&mut tmp).await?;
        if k == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "WebSocket 连接提前关闭",
            ));
        }
        buf.extend_from_slice(&tmp[..k]);
    }
    Ok(buf.drain(..n).collect())
}

fn is_eof(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
    )
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
) -> io::Result<()> {
    let mut header = Vec::with_capacity(10);
    header.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len < 126 {
        header.push(len as u8);
    } else if len <= u16::MAX as usize {
        header.push(126);
        header.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        header.push(127);
        header.extend_from_slice(&(len as u64).to_be_bytes());
    }
    writer.write_all(&header).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

/// 从头部表里取 Cookie。
fn cookie(head: &HeadInfo, name: &str) -> Option<String> {
    let needle = format!("{name}=");
    for raw in head
        .headers
        .iter()
        .filter(|h| h.is("cookie"))
        .map(|h| h.value.as_str())
    {
        for part in raw.split(';') {
            let part = part.trim();
            if let Some(v) = part.strip_prefix(&needle) {
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// 供测试/其他模块构造请求（`auth` 的 HTTP 与 WS 共用同一套 Cookie 解析语义）。
#[allow(dead_code)]
fn _assert_same_cookie_api(req: &HttpRequest) {
    // 仅用于编译期确认类型仍然可用；不参与运行。
    let _ = req.url();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rfc6455_accept_key() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn broadcast_reaches_everyone() {
        let hub = WsHub::new();
        let (a, mut ra) = hub.register(false);
        let (b, mut rb) = hub.register(false);
        hub.broadcast("smscount", Some(0), json!({"total": 3, "unread": 1}));

        for (client, rx, tag) in [(&a, &mut ra, "连接 A"), (&b, &mut rb, "连接 B")] {
            let out = rx.try_recv().unwrap_or_else(|_| panic!("{tag} 该收到推送"));
            match out {
                WsOut::Text(text) => {
                    assert!(text.contains("\"type\":\"smscount\""), "{tag}: {text}");
                    assert!(text.contains("\"unread\":1"), "{tag}: {text}");
                }
                other => panic!("{tag} 收到非文本帧: {other:?}"),
            }
            assert!(!client.display);
        }
        assert_eq!(hub.client_count(), 2);
        assert_eq!(hub.active_count(), 2);
    }

    #[test]
    fn broken_client_is_dropped_not_fatal() {
        let hub = WsHub::new();
        let (dead, dead_rx) = hub.register(false);
        drop(dead_rx); // 写 task 已退出
        let (_alive, mut alive_rx) = hub.register(false);

        hub.broadcast("sms", None, json!([{"index": 1}]));

        // 死连接被回收
        assert_eq!(hub.client_count(), 1);
        assert!(!hub.lock().iter().any(|c| c.id == dead.id));
        // 活着的照常收到
        match alive_rx.try_recv().expect("活着的连接该照常收到") {
            WsOut::Text(text) => assert!(text.contains("\"type\":\"sms\"")),
            other => panic!("非文本帧: {other:?}"),
        }
    }

    #[test]
    fn display_clients_are_not_active_viewers() {
        let hub = WsHub::new();
        let (_d, _drx) = hub.register(true);
        let (_a, _arx) = hub.register(false);
        assert_eq!(hub.client_count(), 2);
        assert_eq!(hub.active_count(), 1);
    }

    #[test]
    fn ws_command_parses_and_defaults() {
        let c: WsCommand =
            serde_json::from_str(r#"{"action":"mode_set","modem_id":2,"value":"LTE"}"#).unwrap();
        assert_eq!(c.action, "mode_set");
        assert_eq!(c.modem_id, 2);
        assert_eq!(c.value, "LTE");
        // 没给的字段按零值（屏端只发它关心的那几个）
        assert_eq!(c.index, "");
        assert_eq!(c.number, "");
        assert_eq!(c.text, "");

        let c: WsCommand = serde_json::from_str(r#"{"action":"snapshot"}"#).unwrap();
        assert_eq!(c.action, "snapshot");
        assert_eq!(c.modem_id, 0);

        // index 是**字符串**（屏端按存储位置给，与 SMS.Index 同型）
        let c: WsCommand =
            serde_json::from_str(r#"{"action":"sms_read","modem_id":0,"index":"3"}"#).unwrap();
        assert_eq!(c.index, "3");
        let c: WsCommand = serde_json::from_str(
            r#"{"action":"sms_send","modem_id":1,"number":"10086","text":"CXHF"}"#,
        )
        .unwrap();
        assert_eq!(c.number, "10086");
        assert_eq!(c.text, "CXHF");
        // 乱七八糟的帧不该 panic（handle_text 里解析失败直接 return）
        assert!(serde_json::from_str::<WsCommand>("not json").is_err());
    }

    #[test]
    fn sms_index_must_be_a_plain_number() {
        assert_eq!(parse_index("3"), Some(3));
        assert_eq!(parse_index(" 12 "), Some(12));
        assert_eq!(parse_index(""), None);
        assert_eq!(parse_index("abc"), None);
        assert_eq!(parse_index("-1"), None);
        assert_eq!(parse_index("3 4"), None);
    }

    #[tokio::test]
    async fn frame_codec_roundtrip() {
        // 客户端 → 服务端：带 mask 的文本帧
        let (client, mut server) = tokio::io::duplex(1024);
        let mut client = client;
        let payload = b"{\"action\":\"snapshot\"}";
        let mut frame = vec![0x81, 0x80 | payload.len() as u8];
        let mask = [1u8, 2, 3, 4];
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i & 3]));
        client.write_all(&frame).await.unwrap();

        let mut buf = Vec::new();
        let (opcode, got) = read_frame(&mut server, &mut buf).await.unwrap().unwrap();
        assert_eq!(opcode, 0x1);
        assert_eq!(got, payload);

        // 服务端 → 客户端：不带 mask
        let mut out = Vec::new();
        let (mut sink, mut source) = tokio::io::duplex(1024);
        write_frame(&mut sink, 0x1, b"hi").await.unwrap();
        drop(sink);
        source.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, b"\x81\x02hi");
    }

    #[tokio::test]
    async fn frame_codec_handles_leftover_bytes() {
        // 握手时多读到的字节（leftover）必须先被消费，不能丢
        let mut buf = b"\x81\x02hi".to_vec();
        let (mut empty, _keep) = tokio::io::duplex(16);
        let (opcode, payload) = read_frame(&mut empty, &mut buf).await.unwrap().unwrap();
        assert_eq!(opcode, 0x1);
        assert_eq!(payload, b"hi");
        assert!(buf.is_empty());
    }

    #[tokio::test]
    async fn oversized_frame_is_rejected() {
        let (mut client, mut server) = tokio::io::duplex(64);
        // 127 扩展长度 = MAX_FRAME+1
        let mut frame = vec![0x81, 127];
        frame.extend_from_slice(&((MAX_FRAME as u64) + 1).to_be_bytes());
        client.write_all(&frame).await.unwrap();
        let mut buf = Vec::new();
        assert!(read_frame(&mut server, &mut buf).await.is_err());
    }
}
