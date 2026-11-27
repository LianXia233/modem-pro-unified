//! ubus 会话语义方法。
//!
//! ## 有效性的判定口径（安全相关）
//!
//! `session.get` 返回成功载荷还不够：
//!
//! 1. **匿名 sid（全 0）必须直接拒绝** —— 它在 ubus 里是合法的「未认证会话」，
//!    某些 rpcd 版本会对它返回成功载荷；客户端把 cookie 设成 32 个 0 就能过闸；
//! 2. **返回的 `ubus_rpc_session` 必须与请求的 sid 一致** —— 防止把别的会话的
//!    载荷误当成「当前会话有效」；
//! 3. **过期时间必须未到**（`expires`，Unix 秒）—— rpcd 可能返回一个已过期
//!    但尚未回收的会话。
//!
//! 另外：传输层「有 HTTP 响应但非 2xx / 正文不可解析」属于**明确失败**，
//! 必须返回 `Ok(false)`；只有「连不上 / 超时」才返回 `Err`，让上层按
//! 「rpcd 不可用」降级（见 `http::auth`）。

use serde_json::{json, Value};

use crate::error::{msg, Result};

use super::rpc::ok_payload;
use super::transport;
use super::UbusClient;

/// 匿名会话 ID（ubus 约定：全 0）。
pub const ANONYMOUS: &str = "00000000000000000000000000000000";

/// `session.login`：成功返回会话 ID。
pub fn login(client: &UbusClient, username: &str, password: &str) -> Result<String> {
    let resp = client.call(
        ANONYMOUS,
        "session",
        "login",
        json!({ "username": username, "password": password }),
    )?;
    if let Some(obj) = ok_payload(&resp) {
        if let Some(sid) = obj.get("ubus_rpc_session").and_then(Value::as_str) {
            if !sid.is_empty() && sid != ANONYMOUS {
                return Ok(sid.to_string());
            }
        }
    }
    Err(msg("ubus session.login 失败（用户名或密码错误）"))
}

/// `session.destroy`：注销一个会话（登出时调用）。
///
/// 不注销的话，每次登录都会在 rpcd 里新建一个会话，登出只删浏览器 cookie，
/// 会话槽位一直累积到 rpcd 自己过期。
pub fn destroy(client: &UbusClient, sid: &str) -> Result<()> {
    if sid.is_empty() || sid == ANONYMOUS {
        return Ok(());
    }
    let resp = client.call(sid, "session", "destroy", json!({}))?;
    if ok_payload(&resp).is_some() {
        Ok(())
    } else {
        Err(msg("ubus session.destroy 未成功"))
    }
}

/// `session.get`：会话有效返回 true。
///
/// `Err` 只代表「ubus 不可用」；明确的无效/异常响应一律 `Ok(false)`。
pub fn valid(client: &UbusClient, sid: &str) -> Result<bool> {
    if sid.is_empty() || sid == ANONYMOUS {
        return Ok(false);
    }
    let body = super::rpc::call_body(sid, "session", "get", json!({}));
    let raw = match transport::post_checked(client, &body) {
        Ok(raw) => raw,
        Err(e) if e.is_unavailable() => return Err(msg(e.to_string())),
        Err(e) => {
            // HTTP 有响应但不可用：绝不能放行，也不能当成「rpcd 没起来」。
            log::warn!("ubus 会话校验被明确拒绝（sid 前 8 位 {}…）: {e}", &sid[..sid.len().min(8)]);
            return Ok(false);
        }
    };
    let resp: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("ubus 会话校验响应不是 JSON，按无效处理: {e}");
            return Ok(false);
        }
    };
    Ok(session_payload_valid(&resp, sid, crate::logging::unix_now()))
}

/// 纯判定：响应载荷是否确实代表「`sid` 这个会话有效」。
fn session_payload_valid(resp: &Value, sid: &str, now: i64) -> bool {
    let Some(obj) = ok_payload(resp) else {
        return false;
    };
    // 如果 rpcd 回显了会话 ID，必须与请求一致
    match obj.get("ubus_rpc_session").and_then(Value::as_str) {
        Some(got) if got != sid => return false,
        None => {}
        Some(_) => {}
    }
    // 过期时间（Unix 秒）；缺失视为不判断（部分精简 rpcd 不回该字段）
    if let Some(expires) = obj.get("expires").and_then(Value::as_i64) {
        if expires > 0 && expires <= now {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(v: Value) -> Value {
        json!({ "result": [0, v] })
    }

    #[test]
    fn anonymous_sid_is_invalid_without_calling_ubus() {
        let client = UbusClient::from_url("http://127.0.0.1:1/ubus");
        assert!(!valid(&client, ANONYMOUS).unwrap());
        assert!(!valid(&client, "").unwrap());
    }

    #[test]
    fn payload_requires_ok_result() {
        assert!(!session_payload_valid(&json!({ "result": [2, {}] }), "abc", 0));
        assert!(!session_payload_valid(&json!({ "nope": 1 }), "abc", 0));
    }

    #[test]
    fn payload_session_id_must_match() {
        let ok = payload(json!({ "ubus_rpc_session": "abc", "expires": 0 }));
        assert!(session_payload_valid(&ok, "abc", 100));
        // 回显了别的 sid：不能当成本会话有效
        assert!(!session_payload_valid(&ok, "def", 100));
    }

    #[test]
    fn payload_expiry_is_enforced() {
        let expired = payload(json!({ "ubus_rpc_session": "abc", "expires": 50 }));
        assert!(!session_payload_valid(&expired, "abc", 100));
        let future = payload(json!({ "ubus_rpc_session": "abc", "expires": 500 }));
        assert!(session_payload_valid(&future, "abc", 100));
        // expires=0 表示 rpcd 未给过期时间：按有效处理（缺失同义）
        let no_expiry = payload(json!({ "ubus_rpc_session": "abc", "expires": 0 }));
        assert!(session_payload_valid(&no_expiry, "abc", 100));
    }
}
