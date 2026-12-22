//! 新短信 Webhook 转发（`[forward]` 段）。
//!
//! 与 `[wechat]` 并列的通用通知通道：把新短信按可配置 JSON 模板 POST 到
//! 任意 HTTP(S) 地址（飞书机器人、钉钉机器人、Telegram Bot、ServerChan、
//! 自建 webhook 都行）。纯逻辑（模板渲染、URL 校验）放本文件，运行期状态与
//! 发送在 [`client`]。

pub mod client;

use serde::{Deserialize, Serialize};

pub const PLACEHOLDERS: [&str; 5] = ["{modem}", "{number}", "{time}", "{content}", "{parts}"];

/// 默认 JSON 模板（与 `config/forward.rs` 保持一致，页面「恢复默认」按钮用）。
pub const DEFAULT_TEMPLATE: &str = crate::config::DEFAULT_FORWARD_TEMPLATE;

/// 一条短信的模板变量（与 `wechat::SmsVars` 同构，避免跨模块依赖内部细节）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForwardVars {
    pub modem: String,
    pub number: String,
    pub time: String,
    pub content: String,
    pub total: usize,
    pub index: usize,
}

impl ForwardVars {
    pub fn single(modem: &str, number: &str, time: &str, content: &str) -> Self {
        Self {
            modem: modem.to_string(),
            number: number.to_string(),
            time: time.to_string(),
            content: content.to_string(),
            total: 1,
            index: 1,
        }
    }

    pub fn parts_text(&self) -> String {
        if self.total <= 1 {
            String::new()
        } else {
            format!("（第 {}/{} 条）", self.index.max(1), self.total)
        }
    }
}

/// 把字符串转成可安全嵌入 JSON 字符串字面量内部的形式（不带两侧引号）。
fn json_escape(s: &str) -> String {
    let quoted = serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string());
    quoted
        .strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .unwrap_or("")
        .to_string()
}

/// 渲染 JSON 模板：占位符按 JSON 字符串转义后替换，并校验最终正文是合法 JSON。
///
/// 模板必须是一个 JSON 文档（`transport::post_json` 会带
/// `Content-Type: application/json`）；替换后解析失败说明模板本身写坏了，
/// 直接报错而不是发一段无效 JSON 给对方。
pub fn render_json_template(template: &str, vars: &ForwardVars) -> Result<String, String> {
    let mut out = template.to_string();
    out = out.replace("{modem}", &json_escape(&vars.modem));
    out = out.replace("{number}", &json_escape(&vars.number));
    out = out.replace("{time}", &json_escape(&vars.time));
    out = out.replace("{content}", &json_escape(&vars.content));
    out = out.replace("{parts}", &json_escape(&vars.parts_text()));
    serde_json::from_str::<serde_json::Value>(&out)
        .map_err(|e| format!("Webhook 模板不是合法 JSON（替换占位符后）: {e}"))?;
    Ok(out)
}

/// 校验 Webhook 地址：只允许 http/https，带主机名，不含空白/控制字符。
pub fn valid_url(url: &str) -> bool {
    let u = url.trim();
    if u.is_empty() || u.len() > 2048 {
        return false;
    }
    if u.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let rest = if let Some(r) = u.strip_prefix("https://") {
        r
    } else if let Some(r) = u.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() || host.starts_with(':') {
        return false;
    }
    // 拒绝用户名密码形态，避免凭据进了 URL 又被回显/日志
    if host.contains('@') {
        return false;
    }
    true
}

/// URL 掩码：只露 scheme+host 与路径首段，不泄露 query 里的 token。
pub fn mask_url(url: &str) -> String {
    let u = url.trim();
    if u.is_empty() {
        return String::new();
    }
    let (scheme, rest) = match u.split_once("://") {
        Some((a, b)) => (format!("{a}://"), b),
        None => (String::new(), u),
    };
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = &rest[..host_end];
    let tail = &rest[host_end..];
    let path = tail.split(['?', '#']).next().unwrap_or("");
    let has_query = tail.contains('?');
    // 路径本身也可能带 token（Telegram `/bot<token>/sendMessage`、ServerChan 等），
    // 所以只保留 scheme+host 与「有路径」的提示，绝不回显路径内容。
    let path_hint = if path.is_empty() || path == "/" { "" } else { "/…" };
    if has_query {
        format!("{scheme}{host}{path_hint}?***")
    } else if path_hint.is_empty() {
        format!("{scheme}{host}")
    } else {
        format!("{scheme}{host}{path_hint}")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ForwardSendRecord {
    pub at: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub msg: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub test: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn default_template_renders_valid_json() {
        let v = ForwardVars::single("模组 0", "+8613800138000", "26/12/22,10:00:00+32", "验证码 \"123\"\nok");
        let out = render_json_template(DEFAULT_TEMPLATE, &v).unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["sender"], "+8613800138000");
        assert_eq!(parsed["content"], "验证码 \"123\"\nok");
        assert_eq!(parsed["modem"], "模组 0");
    }

    #[test]
    fn placeholder_injection_stays_inside_json_string() {
        let v = ForwardVars::single("m", "10086", "t", "x\",\"admin\":true,\"y\":\"");
        let out = render_json_template(DEFAULT_TEMPLATE, &v).unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["content"], "x\",\"admin\":true,\"y\":\"");
        assert!(parsed.get("admin").is_none());
    }

    #[test]
    fn invalid_template_rejected() {
        assert!(render_json_template("{\"text\":\"{content}\"", &ForwardVars::default()).is_err());
        assert!(render_json_template("not json", &ForwardVars::default()).is_err());
    }

    #[test]
    fn url_validation_and_mask() {
        assert!(valid_url("https://example.com/hook"));
        assert!(valid_url("http://192.168.1.2:8080/api?token=abc"));
        assert!(!valid_url("file:///etc/passwd"));
        assert!(!valid_url("ftp://example.com/x"));
        assert!(!valid_url("https://"));
        assert!(!valid_url("https://user:pass@example.com/hook"));
        assert!(!valid_url("https://example.com/a b"));
        assert_eq!(mask_url("https://example.com/hook?token=secret"), "https://example.com/…?***");
        assert_eq!(mask_url("https://example.com/hook"), "https://example.com/…");
        // 路径里带 token 也不能露出来
        assert_eq!(mask_url("https://api.telegram.org/botSECRET/sendMessage"), "https://api.telegram.org/…");
        assert_eq!(mask_url("https://example.com"), "https://example.com");
    }

    #[test]
    fn parts_placeholder_for_long_sms() {
        let mut v = ForwardVars::single("m", "10086", "t", "hello");
        v.total = 3;
        v.index = 2;
        assert_eq!(v.parts_text(), "（第 2/3 条）");
        assert_eq!(ForwardVars::single("m", "1", "t", "c").parts_text(), "");
    }
}
