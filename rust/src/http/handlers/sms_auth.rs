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
    if let Err(e) = persist_password(&state.config_path, &state.smsauth, &password) {
        return response::fail(req, -1, &format!("写入配置失败：{e}"));
    }
    response::ok(
        req,
        json!({ "required": state.smsauth.required(&state.cfg) }),
    )
}

/// 持久化并经运行期状态应用新短信密码（空串 = 关闭锁）。
///
/// 顺序必须是**先写盘、成功后才改内存**：写盘失败时保持原密码/现有 token 不变，
/// 否则页面会看到「已启用」但重启后又丢失（或反过来写盘成功但内存没切）。
/// 密码统一 trim 后写入与生效，避免首尾空白造成两端校验不一致。
pub(crate) fn persist_password(
    config_path: &str,
    auth: &smsauth::SmsAuth,
    raw_password: &str,
) -> crate::error::Result<()> {
    let trimmed = raw_password.trim();
    crate::config::patch::set_string(config_path, "sms", "sms_password", trimmed)?;
    auth.set_password(trimmed);
    log::info!(
        "短信锁已{}（已写入 config.toml）",
        if trimmed.is_empty() { "关闭" } else { "启用" }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn tmp_config(tag: &str, password: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("modemd-sms-auth-{}-{tag}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");
        let _ = std::fs::write(
            &path,
            format!("# 注释保留
[sms]
sms_password = \"{password}\"\n"),
        );
        path
    }

    #[test]
    fn persist_password_success_trims_and_persists() {
        let path = tmp_config("ok", "oldpass");
        let cfg = Config::default();
        let auth = smsauth::SmsAuth::new();
        auth.set_password("oldpass");

        persist_password(&path.to_string_lossy(), &auth, "  newpass  ").unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("sms_password = \"newpass\""), "应写入 trim 后的密码: {text}");
        assert!(!text.contains("  newpass  "), "配置里不应保留首尾空白");
        // 运行期已切到新密码，旧 token 失效
        assert!(auth.verify(&cfg, "192.0.2.1", "newpass").is_ok());
        assert!(auth.verify(&cfg, "192.0.2.1", "oldpass").is_err());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn persist_password_write_failure_keeps_live_password() {
        let cfg = Config::default();
        let auth = smsauth::SmsAuth::new();
        auth.set_password("oldpass");
        let tok = auth.verify(&cfg, "192.0.2.2", "oldpass").unwrap();

        // 目录不存在 ⇒ 读取配置失败，必须返回 Err 且不动内存状态
        let bad = std::env::temp_dir()
            .join(format!("modemd-sms-missing-{}", std::process::id()))
            .join("nope")
            .join("config.toml");
        let err = persist_password(&bad.to_string_lossy(), &auth, "newpass");
        assert!(err.is_err());
        assert!(auth.valid(&cfg, &tok), "写盘失败不能清掉现有解锁 token");
        assert!(auth.verify(&cfg, "192.0.2.2", "oldpass").is_ok(), "旧密码应继续有效");
        assert!(auth.verify(&cfg, "192.0.2.2", "newpass").is_err(), "新密码不能提前生效");
    }

    #[test]
    fn persist_password_empty_disables_lock() {
        let path = tmp_config("off", "oldpass");
        let cfg = Config::default();
        let auth = smsauth::SmsAuth::new();
        auth.set_password("oldpass");
        persist_password(&path.to_string_lossy(), &auth, "   ").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("sms_password = \"\""), "{text}");
        assert!(!auth.required(&cfg));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
