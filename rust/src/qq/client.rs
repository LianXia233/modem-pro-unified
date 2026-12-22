//! QQ 机器人运行期状态、配置覆盖、token 缓存、节流与短信推送。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::config::qq::{QQ_API_BASE, QQ_TOKEN_URL};
use crate::config::QqConfig;
use crate::error::{msg, Result};
use crate::forward::valid_url;
use crate::modem::model::Sms;
use crate::wechat::{sender_allowed, transport};

use super::{
    check_send_response, cooldown_deadline, combine_plain, keyboard_json, markdown_payload,
    md_cooling, message_url, parse_target_type, parse_token_response, render_sms_markdown,
    render_sms_plain, text_payload, token_cache_secs, token_payload, QqMsgFormat, QqSendRecord,
};

const PUSHED_MAX: usize = 200;
const HTTP_TIMEOUT: u64 = 15;
const SEND_RETRIES: usize = 2;

#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub enabled: Option<bool>,
    pub app_id: Option<String>,
    pub app_secret: Option<String>,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub msg_format: Option<String>,
    pub allowed_senders: Option<String>,
    pub admin_url: Option<String>,
    pub max_per_minute: Option<u32>,
    pub status_push_minutes: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct QqView {
    pub enabled: bool,
    pub configured: bool,
    pub app_id: String,
    pub app_secret_set: bool,
    pub target_type: String,
    pub target_id: String,
    pub msg_format: String,
    pub allowed_senders: String,
    pub admin_url: String,
    pub max_per_minute: u32,
    pub status_push_minutes: u32,
    pub transport_ok: bool,
    pub sent_ok: u64,
    pub sent_fail: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_send: Option<QqSendRecord>,
}

struct CachedToken {
    value: String,
    valid_until: Instant,
}

pub struct QqClient {
    cfg: QqConfig,
    ov: Mutex<Overrides>,
    token: Mutex<Option<CachedToken>>,
    md_cooldown: Mutex<Option<Instant>>,
    send_window: Mutex<VecDeque<Instant>>,
    pushed: Mutex<HashMap<u32, Vec<String>>>,
    last_send: Mutex<Option<QqSendRecord>>,
    sent_ok: AtomicU64,
    sent_fail: AtomicU64,
    seq: AtomicU64,
    api_base: String,
    token_url: String,
}

impl QqClient {
    pub fn new(cfg: &QqConfig) -> Self {
        Self {
            cfg: cfg.clone(),
            ov: Mutex::new(Overrides::default()),
            token: Mutex::new(None),
            md_cooldown: Mutex::new(None),
            send_window: Mutex::new(VecDeque::new()),
            pushed: Mutex::new(HashMap::new()),
            last_send: Mutex::new(None),
            sent_ok: AtomicU64::new(0),
            sent_fail: AtomicU64::new(0),
            seq: AtomicU64::new(1),
            api_base: QQ_API_BASE.to_string(),
            token_url: QQ_TOKEN_URL.to_string(),
        }
    }

    fn enabled(&self) -> bool {
        self.ov.lock().unwrap().enabled.unwrap_or(self.cfg.enabled)
    }

    fn app_id(&self) -> String {
        self.ov
            .lock()
            .unwrap()
            .app_id
            .clone()
            .unwrap_or_else(|| self.cfg.app_id.clone())
            .trim()
            .to_string()
    }

    fn app_secret(&self) -> String {
        self.ov
            .lock()
            .unwrap()
            .app_secret
            .clone()
            .unwrap_or_else(|| self.cfg.app_secret.clone())
            .trim()
            .to_string()
    }

    fn target_type(&self) -> String {
        self.ov
            .lock()
            .unwrap()
            .target_type
            .clone()
            .unwrap_or_else(|| self.cfg.target_type.clone())
            .trim()
            .to_string()
    }

    fn target_id(&self) -> String {
        self.ov
            .lock()
            .unwrap()
            .target_id
            .clone()
            .unwrap_or_else(|| self.cfg.target_id.clone())
            .trim()
            .to_string()
    }

    fn msg_format(&self) -> QqMsgFormat {
        let raw = self
            .ov
            .lock()
            .unwrap()
            .msg_format
            .clone()
            .unwrap_or_else(|| self.cfg.msg_format.clone());
        QqMsgFormat::parse(&raw)
    }

    fn allowed_senders(&self) -> String {
        self.ov
            .lock()
            .unwrap()
            .allowed_senders
            .clone()
            .unwrap_or_else(|| self.cfg.allowed_senders.clone())
    }

    fn admin_url(&self) -> String {
        self.ov
            .lock()
            .unwrap()
            .admin_url
            .clone()
            .unwrap_or_else(|| self.cfg.admin_url.clone())
            .trim()
            .to_string()
    }

    fn max_per_minute(&self) -> u32 {
        self.ov
            .lock()
            .unwrap()
            .max_per_minute
            .unwrap_or(self.cfg.max_per_minute)
            .min(60)
    }

    pub fn status_push_minutes(&self) -> u32 {
        self.ov
            .lock()
            .unwrap()
            .status_push_minutes
            .unwrap_or(self.cfg.status_push_minutes)
            .min(1440)
    }

    /// 是否已启用且三要素齐全（定时巡检用来跳过未就绪通道）。
    pub fn is_ready(&self) -> bool {
        self.enabled() && !self.app_id().is_empty() && !self.app_secret().is_empty() && !self.target_id().is_empty()
    }

    pub fn view(&self) -> QqView {
        let app_id = self.app_id();
        let secret = self.app_secret();
        let target_id = self.target_id();
        QqView {
            enabled: self.enabled(),
            configured: !app_id.is_empty() && !secret.is_empty() && !target_id.is_empty(),
            app_id,
            app_secret_set: !secret.is_empty(),
            target_type: parse_target_type(&self.target_type()).to_string(),
            target_id,
            msg_format: self.msg_format().as_str().to_string(),
            allowed_senders: self.allowed_senders(),
            admin_url: self.admin_url(),
            max_per_minute: self.max_per_minute(),
            status_push_minutes: self.status_push_minutes(),
            transport_ok: transport::available(),
            sent_ok: self.sent_ok.load(Ordering::Relaxed),
            sent_fail: self.sent_fail.load(Ordering::Relaxed),
            last_send: self.last_send.lock().unwrap().clone(),
        }
    }

    /// 应用 `/api/qq/set`：先整体校验，再一次性生效并返回要写盘的键值对。
    /// `app_secret` 留空表示保持原密钥；目标 ID 与 AppID 按表单值覆盖。
    pub fn apply_set(&self, params: &[(String, String)]) -> Result<Vec<(String, String)>> {
        let mut enabled = None;
        let mut app_id = None;
        let mut app_secret = None;
        let mut target_type = None;
        let mut target_id = None;
        let mut msg_format = None;
        let mut senders = None;
        let mut admin_url = None;
        let mut max_per_minute = None;
        let mut status_push_minutes = None;

        for (k, v) in params {
            match k.as_str() {
                "enabled" => enabled = Some(v == "1" || v == "true" || v == "on"),
                "app_id" => app_id = Some(v.trim().to_string()),
                "app_secret" => {
                    let secret = v.trim().to_string();
                    if !secret.is_empty() {
                        app_secret = Some(secret);
                    }
                }
                "target_type" => {
                    let t = v.trim().to_ascii_lowercase();
                    if !matches!(t.as_str(), "group" | "c2c" | "channel") {
                        return Err(msg("目标类型只能是 group / c2c / channel"));
                    }
                    target_type = Some(t);
                }
                "target_id" => target_id = Some(v.trim().to_string()),
                "msg_format" => {
                    let f = v.trim().to_ascii_lowercase();
                    if !matches!(f.as_str(), "auto" | "markdown" | "text") {
                        return Err(msg("消息格式只能是 auto / markdown / text"));
                    }
                    msg_format = Some(f);
                }
                "allowed_senders" => senders = Some(v.clone()),
                "admin_url" => {
                    let u = v.trim().to_string();
                    if !u.is_empty() && !valid_url(&u) {
                        return Err(msg("管理页地址必须是 http:// 或 https:// 开头的有效地址"));
                    }
                    if !u.is_empty() && !u.starts_with("https://") {
                        return Err(msg("QQ 内嵌跳转按钮要求管理页地址使用 https://"));
                    }
                    admin_url = Some(u);
                }
                "max_per_minute" => {
                    let n: u32 = v.trim().parse().map_err(|_| msg("每分钟上限必须是 0~60 的整数"))?;
                    if n > 60 {
                        return Err(msg("每分钟上限不能超过 60"));
                    }
                    max_per_minute = Some(n);
                }
                "status_push_minutes" => {
                    let n: u32 = v
                        .trim()
                        .parse()
                        .map_err(|_| msg("定时状态推送间隔必须是 0~1440 的整数（分钟）"))?;
                    if n > 1440 {
                        return Err(msg("定时状态推送间隔不能超过 1440 分钟"));
                    }
                    status_push_minutes = Some(n);
                }
                _ => {}
            }
        }

        // 用「当前生效值 + 本次修改」做启用前完整性校验
        let cand_enabled = enabled.unwrap_or_else(|| self.enabled());
        let cand_app_id = app_id.clone().unwrap_or_else(|| self.app_id());
        let cand_secret = app_secret.clone().unwrap_or_else(|| self.app_secret());
        let cand_target = target_id.clone().unwrap_or_else(|| self.target_id());
        if cand_enabled {
            if cand_app_id.is_empty() {
                return Err(msg("启用前必须填写 QQ 机器人 AppID"));
            }
            if cand_secret.is_empty() {
                return Err(msg("启用前必须填写 QQ 机器人 AppSecret"));
            }
            if cand_target.is_empty() {
                return Err(msg("启用前必须填写目标群 / 用户 / 频道 ID"));
            }
        }

        let mut ov = self.ov.lock().unwrap();
        let mut writes = Vec::new();
        if let Some(b) = enabled {
            ov.enabled = Some(b);
            writes.push(("enabled".into(), b.to_string()));
        }
        if let Some(v) = app_id {
            ov.app_id = Some(v.clone());
            writes.push(("app_id".into(), v));
        }
        if let Some(v) = app_secret {
            // 密钥变更后强制下次重新取 token
            self.token.lock().unwrap().take();
            ov.app_secret = Some(v.clone());
            writes.push(("app_secret".into(), v));
        }
        if let Some(v) = target_type {
            ov.target_type = Some(v.clone());
            writes.push(("target_type".into(), v));
        }
        if let Some(v) = target_id {
            ov.target_id = Some(v.clone());
            writes.push(("target_id".into(), v));
        }
        if let Some(v) = msg_format {
            ov.msg_format = Some(v.clone());
            writes.push(("msg_format".into(), v));
        }
        if let Some(v) = senders {
            ov.allowed_senders = Some(v.clone());
            writes.push(("allowed_senders".into(), v));
        }
        if let Some(v) = admin_url {
            ov.admin_url = Some(v.clone());
            writes.push(("admin_url".into(), v));
        }
        if let Some(v) = max_per_minute {
            ov.max_per_minute = Some(v);
            writes.push(("max_per_minute".into(), v.to_string()));
        }
        if let Some(v) = status_push_minutes {
            ov.status_push_minutes = Some(v);
            writes.push(("status_push_minutes".into(), v.to_string()));
        }
        Ok(writes)
    }

    fn record(&self, r: &Result<()>, test: bool) {
        match r {
            Ok(()) => self.sent_ok.fetch_add(1, Ordering::Relaxed),
            Err(_) => self.sent_fail.fetch_add(1, Ordering::Relaxed),
        };
        *self.last_send.lock().unwrap() = Some(QqSendRecord {
            at: crate::logging::timestamp(),
            ok: r.is_ok(),
            msg: match r {
                Ok(()) => String::new(),
                Err(e) => e.to_string(),
            },
            test,
        });
    }

    /// 取 access_token：缓存有效期内复用；即将过期则刷新。
    fn token(&self) -> Result<String> {
        let mut cache = self.token.lock().unwrap();
        if let Some(t) = cache.as_ref() {
            if Instant::now() < t.valid_until {
                return Ok(t.value.clone());
            }
        }
        let body = token_payload(&self.app_id(), &self.app_secret()).to_string();
        let raw = transport::post_json(&self.token_url, Some(&body), HTTP_TIMEOUT)?;
        let (value, expires_in) = parse_token_response(&raw).map_err(msg)?;
        *cache = Some(CachedToken {
            value: value.clone(),
            valid_until: Instant::now() + Duration::from_secs(token_cache_secs(expires_in)),
        });
        Ok(value)
    }

    fn invalidate_token(&self) {
        self.token.lock().unwrap().take();
    }

    fn throttle_check(&self) -> Result<()> {
        let max = self.max_per_minute();
        if max == 0 {
            return Ok(());
        }
        let now = Instant::now();
        let mut w = self.send_window.lock().unwrap();
        while w.front().is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60)) {
            w.pop_front();
        }
        if w.len() >= max as usize {
            return Err(msg(format!("QQ 通道达到每分钟上限（{max} 条），本条已跳过")));
        }
        w.push_back(now);
        Ok(())
    }

    fn post_payload(&self, payload: &Value) -> Result<()> {
        let url = message_url(&self.api_base, &self.target_type(), &self.target_id());
        let body = payload.to_string();
        let mut last_err = String::new();
        for attempt in 1..=SEND_RETRIES {
            let token = match self.token() {
                Ok(t) => t,
                Err(e) => {
                    last_err = e.to_string();
                    if attempt < SEND_RETRIES {
                        std::thread::sleep(Duration::from_secs(attempt as u64));
                        continue;
                    }
                    break;
                }
            };
            let headers = [("Authorization", format!("QQBot {token}"))];
            let r = transport::post_json_with_headers(&url, &headers, Some(&body), HTTP_TIMEOUT)
                .and_then(|raw| check_send_response(&raw).map_err(msg));
            match r {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_err = e.to_string();
                    log::warn!("QQ 机器人发送失败（{attempt}/{SEND_RETRIES}）: {last_err}");
                    self.invalidate_token();
                    if attempt < SEND_RETRIES {
                        std::thread::sleep(Duration::from_secs(attempt as u64));
                    }
                }
            }
        }
        Err(msg(format!("QQ 机器人发送失败: {last_err}")))
    }

    fn send_text(&self, content: &str) -> Result<()> {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        self.post_payload(&text_payload(content, seq))
    }

    fn send_markdown_once(&self, content: &str) -> Result<()> {
        let kb = keyboard_json(&self.admin_url());
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let first = self.post_payload(&markdown_payload(content, seq, kb.as_ref()));
        match first {
            Ok(()) => {
                *self.md_cooldown.lock().unwrap() = None;
                Ok(())
            }
            Err(e) if kb.is_some() => {
                log::warn!("QQ Markdown（含键盘）发送失败，去掉键盘重试: {e}");
                let seq2 = self.seq.fetch_add(1, Ordering::Relaxed);
                match self.post_payload(&markdown_payload(content, seq2, None)) {
                    Ok(()) => {
                        *self.md_cooldown.lock().unwrap() = None;
                        Ok(())
                    }
                    Err(e2) => {
                        *self.md_cooldown.lock().unwrap() = Some(cooldown_deadline(Instant::now()));
                        Err(e2)
                    }
                }
            }
            Err(e) => {
                *self.md_cooldown.lock().unwrap() = Some(cooldown_deadline(Instant::now()));
                Err(e)
            }
        }
    }

    /// 发送一条消息（`throttled=false` 时跳过通道节流，供测试/实时事件使用）。
    pub fn send_text_message(&self, md: &str, plain: &str, throttled: bool) -> Result<()> {
        if throttled {
            self.throttle_check()?;
        }
        match self.msg_format() {
            QqMsgFormat::Text => self.send_text(plain),
            QqMsgFormat::Markdown => self.send_markdown_once(md),
            QqMsgFormat::Auto => {
                if md_cooling(*self.md_cooldown.lock().unwrap(), Instant::now()) {
                    self.send_text(plain)
                } else {
                    match self.send_markdown_once(md) {
                        Ok(()) => Ok(()),
                        Err(e) => {
                            log::warn!("QQ Markdown 不可用，本条回退纯文本: {e}");
                            self.send_text(plain)
                        }
                    }
                }
            }
        }
    }

    pub fn send_test(&self) -> Result<()> {
        let app_id = self.app_id();
        let secret = self.app_secret();
        let target = self.target_id();
        if app_id.is_empty() || secret.is_empty() || target.is_empty() {
            return Err(msg("尚未配置完整的 AppID / AppSecret / 目标 ID"));
        }
        let plain = combine_plain(
            "这是一条来自 modemd 的测试消息，说明 QQ 机器人推送链路已打通。",
            "🔔 QQ 机器人测试",
        );
        let md = "## 🔔 QQ 机器人测试\n**来源**：modemd\n\n这是一条来自 modemd 的测试消息，说明 QQ 机器人推送链路已打通。";
        let r = self.send_text_message(md, &plain, false);
        self.record(&r, true);
        r
    }

    /// 定时状态巡检推送（走通道节流）；配置不完整时返回错误。
    pub fn send_status(&self, plain: &str, md: &str) -> Result<()> {
        if !self.is_ready() {
            return Err(msg("QQ 机器人未启用或配置不完整"));
        }
        let r = self.send_text_message(md, plain, true);
        self.record(&r, false);
        r
    }

    /// 把新收到的短信推送到 QQ（去重 + 发送者过滤），返回成功条数。
    pub fn push_new_sms(&self, modem_id: u32, list: &[Sms]) -> usize {
        if !self.enabled() || list.is_empty() {
            return 0;
        }
        let app_id = self.app_id();
        let secret = self.app_secret();
        let target = self.target_id();
        if app_id.is_empty() || secret.is_empty() || target.is_empty() {
            log::debug!("QQ 推送：配置不完整，跳过");
            return 0;
        }
        let allowed = self.allowed_senders();
        let mut fresh: Vec<&Sms> = Vec::new();
        {
            let mut pushed = self.pushed.lock().unwrap();
            let seen = pushed.entry(modem_id).or_default();
            for s in list {
                if s.is_sent() {
                    continue;
                }
                let key = format!("{}|{}|{}", s.index, s.timestamp, s.number);
                if !seen.iter().any(|k| k == &key) {
                    if sender_allowed(&s.number, &allowed) {
                        fresh.push(s);
                    }
                    if seen.len() >= PUSHED_MAX {
                        seen.remove(0);
                    }
                    seen.push(key);
                }
            }
        }
        if fresh.is_empty() {
            return 0;
        }
        let label = format!("模组 {modem_id}");
        let mut sent = 0usize;
        for s in &fresh {
            let parts = if s.part_total > 1 {
                format!("（第 {}/{} 条）", s.part_seq.max(1), s.part_total)
            } else {
                String::new()
            };
            let plain = render_sms_plain(&label, &s.number, &s.timestamp, &s.content, &parts);
            let md = render_sms_markdown(&label, &s.number, &s.timestamp, &s.content, &parts);
            let r = self.send_text_message(&md, &plain, true);
            self.record(&r, false);
            match r {
                Ok(()) => sent += 1,
                Err(e) => log::warn!("QQ 推送失败（模组 {modem_id}）: {e}"),
            }
        }
        if sent > 0 {
            log::info!("QQ 推送：已推送 {sent} 条新短信（模组 {modem_id}）");
        }
        sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> QqConfig {
        QqConfig {
            enabled: true,
            app_id: "102030".into(),
            app_secret: "secret".into(),
            target_type: "group".into(),
            target_id: "OPENID".into(),
            msg_format: "auto".into(),
            max_per_minute: 10,
            ..Default::default()
        }
    }

    #[test]
    fn view_masks_secret_and_validates_config() {
        let c = QqClient::new(&cfg());
        let v = c.view();
        assert!(v.app_secret_set);
        assert!(v.configured);
        assert_eq!(v.target_id, "OPENID");

        let c2 = QqClient::new(&QqConfig::default());
        let err = c2.apply_set(&[
            ("enabled".into(), "1".into()),
            ("app_id".into(), "1".into()),
            ("app_secret".into(), "s".into()),
            ("target_id".into(), "".into()),
        ]);
        assert!(err.is_err());
        assert!(c2.apply_set(&[("target_type".into(), "bad".into())]).is_err());
        assert!(c2.apply_set(&[("msg_format".into(), "html".into())]).is_err());
        assert!(c2.apply_set(&[("max_per_minute".into(), "61".into())]).is_err());
        assert!(c2.apply_set(&[("admin_url".into(), "http://router".into())]).is_err());
    }

    #[test]
    fn apply_set_keeps_secret_when_blank_and_writes_changes() {
        let c = QqClient::new(&cfg());
        let w = c
            .apply_set(&[
                ("enabled".into(), "1".into()),
                ("app_secret".into(), "   ".into()),
                ("msg_format".into(), "markdown".into()),
                ("max_per_minute".into(), "30".into()),
            ])
            .unwrap();
        assert!(w.iter().all(|(k, _)| k != "app_secret"));
        assert_eq!(c.app_secret(), "secret");
        assert_eq!(c.msg_format(), QqMsgFormat::Markdown);
        assert_eq!(c.max_per_minute(), 30);
    }

    #[test]
    fn throttle_blocks_after_limit() {
        let c = QqClient::new(&QqConfig {
            max_per_minute: 2,
            ..cfg()
        });
        assert!(c.throttle_check().is_ok());
        assert!(c.throttle_check().is_ok());
        assert!(c.throttle_check().is_err());
    }

    #[test]
    fn forbidden_sender_not_pushed() {
        let c = QqClient::new(&QqConfig {
            allowed_senders: "10086".into(),
            ..cfg()
        });
        // 只验证过滤逻辑：不调用网络；allowed_senders 生效时 fresh 为空返回 0
        let sms = Sms {
            index: "1".into(),
            status: "REC UNREAD".into(),
            number: "95588".into(),
            timestamp: "2026-12-22".into(),
            content: "hi".into(),
            ..Default::default()
        };
        assert_eq!(c.push_new_sms(0, &[sms]), 0);
    }
}
