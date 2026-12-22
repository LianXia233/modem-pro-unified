//! 短信锁接口：`/api/sms/auth`、`/api/sms/lock`、`/api/sms/password`。
//!
//! 语义见 [`crate::http::smsauth`]：默认关闭（`[sms] sms_password` 为空），
//! 启用后短信的读/删/发都要先换一个 1 小时有效的 token。

use std::collections::HashMap;

use serde_json::json;

use crate::error::Result;
use crate::http::{request, response, smsauth, AppState, Request};

/// `GET /api/sms/auth_status?sms_token=...` → `{required, unlocked}`
///
/// 页面首屏靠它决定「直接读短信」还是「先渲染解锁卡片」，不用靠 `/api/sms/read`
/// 的报错文案猜锁状态。
pub fn status(
    req: Request,
    state: &AppState,
    query: &HashMap<String, String>,
) -> Result<()> {
    let required = state.smsauth.required(&state.cfg);
    let token = query
        .get("sms_token")
        .or_else(|| query.get("token"))
        .map(String::as_str)
        .unwrap_or("");
    let unlocked = state.smsauth.valid(&state.cfg, token);
    response::ok(
        req,
        json!({ "required": required, "unlocked": unlocked }),
    )
}

/// `POST /api/sms/auth {password}` → `{token, ttl}`
pub fn auth(mut req: Request, state: &AppState, query: &HashMap<String, String>) -> Result<()> {
    let params = request::merge_form(query, &request::read_body(&mut req));
    if !state.smsauth.required(&state.cfg) {
        return response::ok(req, json!({ "required": false, "token": "" }));
    }
    let password = params.get("password").cloned().unwrap_or_default();
    let ip = smsauth::ip_key(&req);
    match state.smsauth.verify(&state.cfg, &ip, &password) {
        Ok(token) => response::ok(req, json!({ "required": true, "token": token, "ttl": 3600 })),
        Err(e) => response::fail(req, -1, &e),
    }
}

/// `POST /api/sms/lock` —— 立即失效当前 token（页面「锁定短信」）。
pub fn lock(req: Request, state: &AppState) -> Result<()> {
    state.smsauth.lock();
    response::ok(req, json!({ "required": state.smsauth.required(&state.cfg) }))
}

/// `POST /api/sms/password {password, sms_token?}` —— 运行期改密码（空串 = 关闭锁）。
///
/// 已启用时必须带有效 `sms_token`（否则任何人一次请求就能把锁改掉/关掉）。
pub fn set_password(
    mut req: Request,
    state: &AppState,
    query: &HashMap<String, String>,
) -> Result<()> {
    let params = request::merge_form(query, &request::read_body(&mut req));
    if state.smsauth.required(&state.cfg) {
        let token = params
            .get("sms_token")
            .or_else(|| params.get("token"))
            .map(String::as_str)
            .unwrap_or("");
        if !state.smsauth.valid(&state.cfg, token) {
            return response::fail(req, -1, "短信已加锁，请先解锁再改密码");
        }
    }
    let password = params.get("password").cloned().unwrap_or_default();
    let trimmed = password.trim().to_string();
    if let Err(e) = crate::config::patch::set_string(
        &state.config_path,
        "sms",
        "sms_password",
        &trimmed,
    ) {
        return response::fail(req, -1, &format!("写入配置失败：{e}"));
    }
    state.smsauth.set_password(&password);
    log::info!(
        "短信锁已{}（已写入 config.toml）",
        if trimmed.is_empty() { "关闭" } else { "启用" }
    );
    response::ok(
        req,
        json!({ "required": state.smsauth.required(&state.cfg) }),
    )
}
