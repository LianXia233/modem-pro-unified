//! `[qq]` 段：QQ 机器人官方 API v2 主动消息推送（对照上游 luci-app-mt5700
//! `qqpush.rs`：AppID/AppSecret 取 access_token、群/C2C/频道目标、文本与
//! Markdown 自适应、内嵌「打开管理页」跳转按钮、每分钟节流）。

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct QqConfig {
    pub enabled: bool,
    pub app_id: String,
    pub app_secret: String,
    /// `group`（默认）/ `c2c` / `channel` / `bind`（给机器人发消息自动绑定 openid）
    pub target_type: String,
    /// 群 openid / 用户 openid / 频道 id
    pub target_id: String,
    /// `auto`（默认，Markdown 失败回退纯文本）/ `markdown` / `text`
    pub msg_format: String,
    /// 只推送这些发送者（逗号分隔子串，留空 = 不限制，与微信/Webhook 同口径）
    pub allowed_senders: String,
    /// 非空时 Markdown 消息附内嵌键盘按钮「打开管理页」
    pub admin_url: String,
    /// 通道级每分钟上限（0 = 不限，最大 60）
    pub max_per_minute: u32,
    /// 定时状态巡检推送间隔（分钟，0 = 关闭）
    pub status_push_minutes: u32,
}

impl QqConfig {
    pub(super) fn normalize(&mut self) {
        let t = self.target_type.trim().to_ascii_lowercase();
        self.target_type = if matches!(t.as_str(), "group" | "c2c" | "channel" | "bind") {
            t
        } else {
            "group".to_string()
        };
        let f = self.msg_format.trim().to_ascii_lowercase();
        self.msg_format = if matches!(f.as_str(), "auto" | "markdown" | "text") {
            f
        } else {
            "auto".to_string()
        };
        if self.max_per_minute > 60 {
            self.max_per_minute = 60;
        }
        if self.status_push_minutes > 1440 {
            self.status_push_minutes = 1440;
        }
        self.app_id = self.app_id.trim().to_string();
        self.app_secret = self.app_secret.trim().to_string();
        self.target_id = self.target_id.trim().to_string();
        self.admin_url = self.admin_url.trim().to_string();
    }
}

/// QQ 开放平台机器人主动消息接口基地址（与上游 mt5700 一致）。
pub const QQ_API_BASE: &str = "https://api.bot.qq.com";
/// 获取 AppAccessToken 接口。
pub const QQ_TOKEN_URL: &str = "https://bots.qq.com/app/getAppAccessToken";
/// token 提前刷新余量（秒）。
pub const QQ_TOKEN_REFRESH_MARGIN: u64 = 120;
/// Markdown 失败后的自动回退冷却（秒）。
pub const QQ_MD_COOLDOWN_SECS: u64 = 600;
