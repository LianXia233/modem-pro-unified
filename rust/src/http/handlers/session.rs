//! 会话相关：`/api/session`、`/api/login`、`/api/logout`。
//!
//! 登录把密码转交 ubus（rpcd）校验，成功后把会话 ID 存进 `modemd_sess` cookie。
//!
//! 失败限流：同 IP 60 秒内最多 5 次失败（与 `config.toml` 的承诺一致），
//! 超限回 `429 + Retry-After`。`/api/login` 是公开路径又监听 `0.0.0.0`，
//! 没有限流就等于无限次猜 root 密码。

use std::collections::HashMap;
use std::net::IpAddr;

use crate::error::Result;
use crate::http::{auth, request, response, AppState};

/// `GET /api/session` —— 当前是否已登录。
///
/// `degraded=true` 表示 rpcd 不可用、闸门处于「降级放行」：页面应隐藏登录条，
/// 而不是显示一个必然失败的登录入口（旧实现两处口径不一致）。
pub fn session(req: crate::http::Request, state: &AppState) -> Result<()> {
    let (logged_in, degraded) = match auth::cookie(&req, auth::SESSION_COOKIE) {
        Some(sid) => match auth::session_state(state, &sid, "本次请求") {
            auth::SessionState::Valid => (true, false),
            auth::SessionState::Invalid => (false, false),
            auth::SessionState::Unavailable => (true, true),
        },
        None => (false, false),
    };
    response::ok(
        req,
        serde_json::json!({
            "logged_in": logged_in,
            "degraded": degraded,
            // 「跟随 LuCI 登录」闸门是否开着（页面据此决定要不要显示登录条）
            "required": state.cfg.require_luci_login(),
            // LuCI 入口：页面「去 LuCI」按钮用，不写死路径
            "login_url": "/cgi-bin/luci/",
        }),
    )
}

/// `POST /api/login` —— 校验密码并下发 cookie。
pub fn login(
    mut req: crate::http::Request,
    state: &AppState,
    query: &HashMap<String, String>,
) -> Result<()> {
    let ip = req
        .remote_addr()
        .map(|a| a.ip())
        .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));

    // 先限流再校验：连密码都不看，避免把 rpcd 也变成爆破放大器。
    if let Some(secs) = auth::login_retry_after(ip) {
        log::warn!("登录尝试过于频繁（{ip}），拒绝并提示等待 {secs}s");
        return response::too_many_requests(req, secs, "登录尝试过于频繁，请稍后再试");
    }

    let params = request::merge_form(query, &request::read_body(&mut req));
    let user = params
        .get("username")
        .cloned()
        .unwrap_or_else(|| "root".to_string());
    let pass = params.get("password").cloned().unwrap_or_default();

    match state.ubus.session_login(&user, &pass) {
        Ok(sid) => {
            auth::note_login(ip, true);
            let cookie = format!(
                "{}={sid}; Path=/; HttpOnly; SameSite=Lax",
                auth::SESSION_COOKIE
            );
            response::with_cookie(req, serde_json::json!({ "sid": sid }), &cookie)
        }
        Err(e) => {
            auth::note_login(ip, false);
            response::fail_status(req, 401, -1, &e.to_string())
        }
    }
}

/// `POST /api/logout` —— 注销 rpcd 会话并清掉 cookie。
pub fn logout(req: crate::http::Request, state: &AppState) -> Result<()> {
    if let Some(sid) = auth::cookie(&req, auth::SESSION_COOKIE) {
        if let Err(e) = state.ubus.session_destroy(&sid) {
            log::warn!("注销 rpcd 会话失败（继续清 cookie）: {e}");
        }
    }
    let expired = format!(
        "{}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax",
        auth::SESSION_COOKIE
    );
    response::with_cookie(req, serde_json::Value::Null, &expired)
}
