//! QQ 机器人通知（`[qq]` 段，对照上游 luci-app-mt5700 `qqpush.rs`）。
//!
//! 纯逻辑（消息体、目标 URL、token 解析、Markdown 降级判定）放本文件，
//! 运行期状态与 HTTPS 发送同样走 `wechat::transport`（curl 薄层，调用方在
//! `spawn_blocking_detached` 中执行，不在 async 任务里做同步阻塞 IO）。

pub mod client;
pub mod gateway;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::qq::{QQ_MD_COOLDOWN_SECS, QQ_TOKEN_REFRESH_MARGIN};

pub const DEFAULT_MAX_PER_MINUTE: u32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QqMsgFormat {
    Auto,
    Markdown,
    Text,
}

impl QqMsgFormat {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "markdown" => Self::Markdown,
            "text" => Self::Text,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Markdown => "markdown",
            Self::Text => "text",
        }
    }
}

/// 目标类型归一化：未知值一律按 `group` 处理（与上游默认一致）。
pub fn parse_target_type(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "c2c" => "c2c",
        "channel" => "channel",
        "bind" => "bind",
        _ => "group",
    }
}

/// 消息发送接口 URL。
pub fn message_url(base: &str, target_type: &str, target_id: &str) -> String {
    let base = base.trim_end_matches('/');
    let id = target_id.trim();
    match parse_target_type(target_type) {
        "channel" => format!("{base}/channels/{id}/messages"),
        "c2c" => format!("{base}/v2/users/{id}/messages"),
        _ => format!("{base}/v2/groups/{id}/messages"),
    }
}

/// 获取 access_token 的请求体。
pub fn token_payload(app_id: &str, app_secret: &str) -> Value {
    json!({ "appId": app_id.trim(), "clientSecret": app_secret.trim() })
}

/// 解析获取 token 的响应，返回 `(access_token, expires_in_secs)`。
pub fn parse_token_response(raw: &str) -> Result<(String, u64), String> {
    let v: Value = serde_json::from_str(raw).map_err(|e| format!("token 响应不是 JSON: {e}"))?;
    if let Some(access) = v.get("access_token").and_then(|x| x.as_str()) {
        if access.trim().is_empty() {
            return Err("token 响应缺少 access_token".into());
        }
        let expires = v
            .get("expires_in")
            .and_then(|x| {
                x.as_u64()
                    .or_else(|| x.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .unwrap_or(7200);
        return Ok((access.to_string(), expires));
    }
    let code = v.get("code").and_then(|x| x.as_i64()).unwrap_or(-1);
    let msg = v.get("message").and_then(|x| x.as_str()).unwrap_or("未知错误");
    Err(format!("获取 access_token 失败（code={code}）: {msg}"))
}

/// token 有效期的安全缓存时长：`expires_in - 提前量`，至少保留 1 秒。
pub fn token_cache_secs(expires_in: u64) -> u64 {
    expires_in.saturating_sub(QQ_TOKEN_REFRESH_MARGIN).max(1)
}

pub fn combine_plain(body: &str, prefix: &str) -> String {
    if prefix.trim().is_empty() {
        body.to_string()
    } else {
        format!("{prefix}\n{body}")
    }
}

pub fn render_sms_plain(modem: &str, number: &str, time: &str, content: &str, parts: &str) -> String {
    format!("📩 新短信{parts}\n模组：{modem}\n号码：{number}\n时间：{time}\n内容：{content}")
}

pub fn render_sms_markdown(modem: &str, number: &str, time: &str, content: &str, parts: &str) -> String {
    format!(
        "## 📩 新短信{parts}\n**模组**：{modem}\n**号码**：{number}\n**时间**：{time}\n\n{content}"
    )
}

/// 纯文本消息体（msg_type=0）。
pub fn text_payload(content: &str, seq: u64) -> Value {
    json!({ "msg_type": 0, "content": content, "msg_seq": seq })
}

/// Markdown 消息体（msg_type=2），可带内嵌跳转键盘。
pub fn markdown_payload(content: &str, seq: u64, keyboard: Option<&Value>) -> Value {
    let mut p = json!({
        "msg_type": 2,
        "markdown": { "content": content },
        "msg_seq": seq
    });
    if let Some(kb) = keyboard {
        p["keyboard"] = kb.clone();
    }
    p
}

/// 内嵌键盘：单击打开管理页的跳转按钮（仅 https 链接，QQ 平台要求）。
pub fn keyboard_json(admin_url: &str) -> Option<Value> {
    let url = admin_url.trim();
    if !url.starts_with("https://") {
        return None;
    }
    Some(json!({
        "content": {
            "rows": [{
                "buttons": [{
                    "id": "modemd_open_admin",
                    "render_data": {
                        "label": "打开管理页",
                        "visited_label": "已打开",
                        "style": 1
                    },
                    "action": {
                        "type": 0,
                        "data": url,
                        "permission": { "type": 2 }
                    }
                }]
            }]
        }
    }))
}

/// 判断发送接口响应是否成功：QQ 成功返回含 `id` 的对象；业务错误含 `code`/`message`。
pub fn check_send_response(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let v: Value = serde_json::from_str(trimmed).map_err(|_| format!("响应不是 JSON: {trimmed}"))?;
    let has_id = v
        .get("id")
        .is_some_and(|x| x.as_str().is_some_and(|s| !s.is_empty()) || x.as_i64().is_some() || x.as_u64().is_some());
    if has_id {
        return Ok(());
    }
    let code = v.get("code").and_then(|x| x.as_i64()).unwrap_or(0);
    let msg = v.get("message").and_then(|x| x.as_str()).unwrap_or("");
    if code == 0 && !v.get("message").is_some_and(|m| m.as_str().is_some_and(|s| !s.is_empty())) {
        return Ok(());
    }
    Err(format!("QQ 接口拒绝（code={code}）: {msg}"))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QqSendRecord {
    pub at: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub msg: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub test: bool,
}

/// Markdown 冷却是否仍生效。
pub fn md_cooling(cooling_until: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    cooling_until.is_some_and(|until| now < until)
}

pub fn cooldown_deadline(now: std::time::Instant) -> std::time::Instant {
    now + std::time::Duration::from_secs(QQ_MD_COOLDOWN_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_urls_match_qq_api_v2() {
        assert_eq!(
            message_url("https://api.bot.qq.com/", "group", "G123"),
            "https://api.bot.qq.com/v2/groups/G123/messages"
        );
        assert_eq!(
            message_url("https://api.bot.qq.com", "c2c", "U1"),
            "https://api.bot.qq.com/v2/users/U1/messages"
        );
        assert_eq!(
            message_url("https://api.bot.qq.com", "channel", "C9"),
            "https://api.bot.qq.com/channels/C9/messages"
        );
        assert_eq!(parse_target_type("weird"), "group");
    }

    #[test]
    fn token_response_accepts_number_or_string_expiry() {
        let (tok, exp) = parse_token_response(r#"{"access_token":"abc","expires_in":"7200"}"#).unwrap();
        assert_eq!(tok, "abc");
        assert_eq!(exp, 7200);
        let (_, exp2) = parse_token_response(r#"{"access_token":"x","expires_in":500}"#).unwrap();
        assert_eq!(exp2, 500);
        assert!(parse_token_response(r#"{"code":1001,"message":"bad secret"}"#).is_err());
        assert!(parse_token_response(r#"{"access_token":""}"#).is_err());
    }

    #[test]
    fn token_cache_margin_bounds() {
        assert_eq!(token_cache_secs(7200), 7080);
        assert_eq!(token_cache_secs(30), 1);
    }

    #[test]
    fn payloads_have_expected_types_and_keyboard_only_for_https() {
        let t = text_payload("hello", 7);
        assert_eq!(t["msg_type"], 0);
        assert_eq!(t["content"], "hello");
        assert_eq!(t["msg_seq"], 7);

        assert!(keyboard_json("http://192.168.1.1/cgi-bin/luci").is_none());
        let kb = keyboard_json("https://router.example/admin").unwrap();
        let m = markdown_payload("## hi", 8, Some(&kb));
        assert_eq!(m["msg_type"], 2);
        assert_eq!(m["markdown"]["content"], "## hi");
        assert_eq!(m["keyboard"]["content"]["rows"][0]["buttons"][0]["action"]["data"], "https://router.example/admin");
        let plain_md = markdown_payload("## hi", 8, None);
        assert!(plain_md.get("keyboard").is_none());
    }

    #[test]
    fn send_response_checks_business_errors() {
        assert!(check_send_response("").is_ok());
        assert!(check_send_response(r#"{"id":"msg-1","timestamp":"123"}"#).is_ok());
        let err = check_send_response(r#"{"code":11255,"message":"msgseq error"}"#).unwrap_err();
        assert!(err.contains("11255"));
    }

    #[test]
    fn markdown_cooldown_expires() {
        let now = std::time::Instant::now();
        assert!(!md_cooling(None, now));
        let until = cooldown_deadline(now);
        assert!(md_cooling(Some(until), now + std::time::Duration::from_secs(1)));
        assert!(!md_cooling(Some(until), until));
    }

    #[test]
    fn sms_render_keeps_content_and_parts() {
        let plain = render_sms_plain("模组 0", "10086", "2026-12-22", "验证码 1234", "（第 1/2 条）");
        assert!(plain.contains("验证码 1234"));
        assert!(plain.contains("（第 1/2 条）"));
        let md = render_sms_markdown("模组 0", "10086", "2026-12-22", "验证码 1234", "");
        assert!(md.contains("## 📩 新短信"));
        assert!(md.contains("**号码**：10086"));
    }
}
