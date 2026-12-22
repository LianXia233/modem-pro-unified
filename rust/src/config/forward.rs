//! `[forward]` 段：新短信通用 Webhook 转发（对应上游 QModem sms_forwarder 的
//! 通用 webhook 能力：飞书 / 钉钉 / Telegram / ServerChan 等只要填地址与模板）。

use serde::Deserialize;

/// 默认 JSON 模板：占位符会被 JSON 转义后填入，整条正文必须仍是合法 JSON。
pub const DEFAULT_FORWARD_TEMPLATE: &str = r#"{"source":"modemd","modem":"{modem}","sender":"{number}","time":"{time}","content":"{content}"}"#;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ForwardConfig {
    pub enabled: bool,
    /// HTTP(S) 目标地址（可带 query token，不写日志/不回显完整值）
    pub url: String,
    /// JSON 请求体模板，支持 `{modem}` `{number}` `{time}` `{content}` `{parts}`
    pub template: String,
    /// 只转发这些发送者（逗号分隔子串，留空 = 不限制，与 `[wechat]` 同口径）
    pub allowed_senders: String,
    /// 定时状态巡检推送间隔（分钟，0 = 关闭）
    pub status_push_minutes: u32,
}

impl Default for ForwardConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: String::new(),
            template: DEFAULT_FORWARD_TEMPLATE.to_string(),
            allowed_senders: String::new(),
            status_push_minutes: 0,
        }
    }
}

impl ForwardConfig {
    pub(super) fn normalize(&mut self) {
        if self.template.trim().is_empty() {
            self.template = DEFAULT_FORWARD_TEMPLATE.to_string();
        }
        if self.status_push_minutes > 1440 {
            self.status_push_minutes = 1440;
        }
    }
}
