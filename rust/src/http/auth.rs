//! 「跟随 LuCI 登录」闸门。
//!
//! 打开后（默认开），除少数放行接口外，`/api/*` 都要求请求里带着有效的
//! LuCI 会话 cookie（`modemd_sess`），会话有效性交给 rpcd（ubus `session.get`）判定。
//! ubus 调不起来（非 OpenWrt / rpcd 未起）时**放行并记日志**，避免把整机用户挡在门外。
//!
//! 放行名单：`/api/version`、`/api/session`、`/api/login`、`/api/logout`；
//! 本机（127.0.0.1）请求免登录（含 ubus 桥进程内调用）。非 `/api/` 路径不再有静态页，由路由层直接 404。

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::proto::Request;
use super::request;
use super::AppState;

/// 会话 cookie 名。
pub const SESSION_COOKIE: &str = "modemd_sess";

/// 会话校验的三态结果。
///
/// 「不可用」与「无效」必须分开：
/// - `Invalid`：ubus 明确说这个会话不成立（或响应异常）→ **拒绝**；
/// - `Unavailable`：连不上 rpcd（非 OpenWrt / rpcd 未起）→ 按配置注释降级放行，
///   同时 `/api/session` 要告诉页面 `degraded=true`，不能显示「请登录」却又能用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Valid,
    Invalid,
    Unavailable,
}

/// 校验一个会话；失败类别见 [`SessionState`]。
pub fn session_state(state: &AppState, sid: &str, ctx: &str) -> SessionState {
    match state.ubus.session_valid(sid) {
        Ok(true) => SessionState::Valid,
        Ok(false) => SessionState::Invalid,
        Err(e) => {
            log::warn!("ubus 会话校验不可用，放行{ctx}: {e}");
            SessionState::Unavailable
        }
    }
}

/// ubus 会话校验 + 仅对「不可用」降级放行（`sid` 来自 Cookie 或 `?luci_sid=`）。
///
/// `ctx` 只进日志（如「本次请求」「本次 WebSocket 连接」），不参与判定。
/// 放行语义必须与 WS 侧逐字一致——两处漂移会变成「HTTP 进不去、WS 进得去」
/// 这类只影响半边的认证缺口，且极难在测试里发现。
pub fn session_valid(state: &AppState, sid: &str, ctx: &str) -> bool {
    session_state(state, sid, ctx) != SessionState::Invalid
}

/// 该请求是否通过闸门。
pub fn is_authorized(state: &AppState, req: &Request) -> bool {
    if !state.cfg.require_luci_login() {
        return true;
    }
    let path = request::path_of(req.url());
    if is_public_path(&path) {
        return true;
    }
    if client_is_localhost(req) {
        return true;
    }
    match cookie(req, SESSION_COOKIE) {
        None => false,
        Some(sid) => session_valid(state, &sid, "本次请求"),
    }
}

/// 放行名单。
pub fn is_public_path(path: &str) -> bool {
    if !path.starts_with("/api/") {
        return true; // 无需保护：非 /api/ 路径已无静态页，路由层直接 404
    }
    matches!(
        path,
        "/api/version" | "/api/session" | "/api/login" | "/api/logout"
    )
}

/// 请求的真实来源地址。
///
/// ## 为什么**只**看 TCP 对端地址
///
/// Tokio 服务直接监听对外端口，`remote_addr()` 就是真实对端，不存在旧实现里
/// 「转发到内部 loopback 端口导致对端恒为 127.0.0.1」的失真问题。
/// 因此这里**不再信任 `X-Real-IP`**：任何客户端都能自带这个头，信任它等于
/// 给局域网里所有人发一张「本机免登录」通行证（旧网关靠覆盖式注入才安全，
/// 现在没有那层网关了，必须直接读 socket 对端）。
fn client_addr(req: &Request) -> Option<IpAddr> {
    req.remote_addr().map(|a| a.ip())
}

fn client_is_localhost(req: &Request) -> bool {
    client_addr(req).map(|ip| ip.is_loopback()).unwrap_or(false)
}

/// 从 Cookie 头里取一个值。
pub fn cookie(req: &Request, name: &str) -> Option<String> {
    let needle = format!("{name}=");
    for raw in req.header_values("Cookie") {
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

/// 登录失败窗口（秒）。
const LOGIN_WINDOW: Duration = Duration::from_secs(60);
/// 窗口内允许的失败次数。
const LOGIN_MAX_FAILS: u32 = 5;
/// 失败表条目上限：超过就清掉已过窗口的条目（防止被随机源地址撑爆）。
const LOGIN_TABLE_CAP: usize = 256;

#[derive(Debug, Clone, Copy)]
struct FailWindow {
    first: Instant,
    count: u32,
}

fn login_fails() -> &'static Mutex<HashMap<IpAddr, FailWindow>> {
    static TABLE: OnceLock<Mutex<HashMap<IpAddr, FailWindow>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 纯判定：这个失败窗口是否已超限；返回还需等待的秒数。
fn retry_after(window: Option<&FailWindow>, now: Instant) -> Option<u64> {
    let w = window?;
    if w.count < LOGIN_MAX_FAILS {
        return None;
    }
    let elapsed = now.saturating_duration_since(w.first);
    if elapsed >= LOGIN_WINDOW {
        return None; // 窗口已滑过：允许重试
    }
    let left = LOGIN_WINDOW - elapsed;
    Some(left.as_secs() + 1)
}

/// `/api/login` 之前调用：超限时返回需要等待的秒数（用于 `Retry-After`）。
///
/// 配置注释承诺「同 IP 60 秒 5 次」，但旧实现完全没有限流 —— 在
/// `listen = 0.0.0.0:9527` 下等于给了一个无限次猜 root 密码的入口。
pub fn login_retry_after(ip: IpAddr) -> Option<u64> {
    let mut table = login_fails().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if table.len() > LOGIN_TABLE_CAP {
        table.retain(|_, w| now.saturating_duration_since(w.first) < LOGIN_WINDOW);
    }
    retry_after(table.get(&ip), now)
}

/// 记录一次登录结果：成功清零，失败累计（窗口从第一次失败起算）。
pub fn note_login(ip: IpAddr, success: bool) {
    let mut table = login_fails().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if success {
        table.remove(&ip);
        return;
    }
    match table.get_mut(&ip) {
        Some(w) if now.saturating_duration_since(w.first) < LOGIN_WINDOW => {
            w.count = w.count.saturating_add(1);
        }
        _ => {
            table.insert(
                ip,
                FailWindow {
                    first: now,
                    count: 1,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_paths_are_exact() {
        assert!(is_public_path("/api/version"));
        assert!(is_public_path("/api/session"));
        assert!(is_public_path("/not-api/whatever"));
        // 前缀匹配不算放行（否则 /api/versionx 会绕过）
        assert!(!is_public_path("/api/versionx"));
        assert!(!is_public_path("/api/snapshot"));
    }

    #[test]
    fn login_window_counts_and_recovers() {
        let now = Instant::now();
        let w = FailWindow {
            first: now - Duration::from_secs(10),
            count: 5,
        };
        // 10 秒前开始、已失败 5 次：还要等约 50 秒
        let wait = retry_after(Some(&w), now).expect("应被限流");
        assert!((49..=51).contains(&wait), "wait={wait}");

        // 次数不够不拦
        let w2 = FailWindow {
            first: now,
            count: 4,
        };
        assert_eq!(retry_after(Some(&w2), now), None);

        // 窗口已滑过就放行
        let w3 = FailWindow {
            first: now - Duration::from_secs(61),
            count: 99,
        };
        assert_eq!(retry_after(Some(&w3), now), None);
    }
}
