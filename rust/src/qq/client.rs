//! QQ 机器人运行期状态、配置覆盖、token 缓存、通道节流与被动回复发送。
//!
//! ## 为什么发送都带 `msg_id`（被动回复）
//!
//! QQ 开放平台已于 2025-04-21 停止 API v2 主动消息推送：没有网关事件上下文的
//! 独立 POST 无法送达。本客户端因此只做**被动回复**——由 [`gateway`] 维持
//! WebSocket 网关连接并记录最近一条入站消息的 `msg_id`，发送时附带
//! `msg_id` + `msg_seq`（同一条入站消息最多回复 5 次）；没有上下文时新短信会
//! 进入待发队列，等用户在 QQ 里给机器人发条消息后按顺序补发。

use std::collections::{HashMap, HashSet, VecDeque};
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
const PENDING_MAX: usize = 20;
const HTTP_TIMEOUT: u64 = 15;
const SEND_RETRIES: usize = 2;
/// 被动回复窗口（秒）：超过这个时间没有新入站消息就不能再回复。
pub(crate) const PASSIVE_REPLY_WINDOW_SECS: u64 = 300;
/// 同一条入站消息最多允许的回复次数（QQ 平台限制）。
pub(crate) const MAX_PASSIVE_SEQ: u32 = 5;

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
    pub gateway_status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub gateway_error: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub gateway_last_event: String,
    pub passive_ready: bool,
    pub pending_count: usize,
    pub sent_ok: u64,
    pub sent_fail: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_send: Option<QqSendRecord>,
}

struct CachedToken {
    value: String,
    valid_until: Instant,
}

/// 最近一条入站消息上下文（被动回复凭据）。
struct InboundContext {
    target_type: String,
    target_id: String,
    msg_id: String,
    expires_at: Instant,
    next_seq: u32,
}

/// 没有被动回复上下文时排队的新短信（`(markdown, plain)`）。
struct PendingAlert {
    md: String,
    plain: String,
}

#[derive(Default)]
struct GatewayState {
    status: String,
    error: String,
    last_event: String,
}

pub struct QqClient {
    cfg: QqConfig,
    ov: Mutex<Overrides>,
    token: Mutex<Option<CachedToken>>,
    md_cooldown: Mutex<Option<Instant>>,
    send_window: Mutex<VecDeque<Instant>>,
    pushed: Mutex<HashMap<u32, Vec<String>>>,
    boot_seeded: Mutex<HashSet<u32>>,
    last_send: Mutex<Option<QqSendRecord>>,
    sent_ok: AtomicU64,
    sent_fail: AtomicU64,
    inbound: Mutex<Option<InboundContext>>,
    pending: Mutex<VecDeque<PendingAlert>>,
    gateway: Mutex<GatewayState>,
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
            boot_seeded: Mutex::new(HashSet::new()),
            last_send: Mutex::new(None),
            sent_ok: AtomicU64::new(0),
            sent_fail: AtomicU64::new(0),
            inbound: Mutex::new(None),
            pending: Mutex::new(VecDeque::new()),
            gateway: Mutex::new(GatewayState {
                status: "stopped".into(),
                ..Default::default()
            }),
            api_base: QQ_API_BASE.to_string(),
            token_url: QQ_TOKEN_URL.to_string(),
        }
    }

    fn enabled(&self) -> bool {
        self.ov.lock().unwrap().enabled.unwrap_or(self.cfg.enabled)
    }

    pub(crate) fn app_id(&self) -> String {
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

    pub(crate) fn target_type(&self) -> String {
        self.ov
            .lock()
            .unwrap()
            .target_type
            .clone()
            .unwrap_or_else(|| self.cfg.target_type.clone())
            .trim()
            .to_string()
    }

    pub(crate) fn target_id(&self) -> String {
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

    /// 网关连接所需凭据（启用且 AppID / AppSecret 齐全时返回）。
    pub(crate) fn gateway_credentials(&self) -> Option<(String, String)> {
        if !self.enabled() {
            return None;
        }
        let id = self.app_id();
        let secret = self.app_secret();
        if id.is_empty() || secret.is_empty() {
            None
        } else {
            Some((id, secret))
        }
    }

    /// 是否已启用且配置可投递（`bind` 模式允许目标 ID 暂时为空）。
    pub fn is_ready(&self) -> bool {
        self.enabled()
            && !self.app_id().is_empty()
            && !self.app_secret().is_empty()
            && (!self.target_id().is_empty() || parse_target_type(&self.target_type()) == "bind")
    }

    pub(crate) fn api_base(&self) -> &str {
        &self.api_base
    }

    /// 供网关任务在线程池里取 access_token（内部走 curl，不能在 async 线程直接调）。
    pub(crate) fn access_token(&self) -> Result<String> {
        self.token()
    }

    pub(crate) fn set_gateway_status(&self, status: &str, error: &str) {
        let mut g = self.gateway.lock().unwrap();
        g.status = status.to_string();
        g.error = error.to_string();
    }

    pub(crate) fn note_gateway_event(&self) {
        self.gateway.lock().unwrap().last_event = crate::logging::timestamp();
    }

    pub fn view(&self) -> QqView {
        let app_id = self.app_id();
        let secret = self.app_secret();
        let target_id = self.target_id();
        let target_type = parse_target_type(&self.target_type());
        let g = self.gateway.lock().unwrap();
        QqView {
            enabled: self.enabled(),
            configured: !app_id.is_empty()
                && !secret.is_empty()
                && (!target_id.is_empty() || target_type == "bind"),
            app_id,
            app_secret_set: !secret.is_empty(),
            target_type: target_type.to_string(),
            target_id,
            msg_format: self.msg_format().as_str().to_string(),
            allowed_senders: self.allowed_senders(),
            admin_url: self.admin_url(),
            max_per_minute: self.max_per_minute(),
            status_push_minutes: self.status_push_minutes(),
            transport_ok: transport::available(),
            gateway_status: g.status.clone(),
            gateway_error: g.error.clone(),
            gateway_last_event: g.last_event.clone(),
            passive_ready: self.has_passive_slot(),
            pending_count: self.pending.lock().unwrap().len(),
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
                    if !matches!(t.as_str(), "group" | "c2c" | "channel" | "bind") {
                        return Err(msg("目标类型只能是 group / c2c / channel / bind"));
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

        let cand_enabled = enabled.unwrap_or_else(|| self.enabled());
        let cand_app_id = app_id.clone().unwrap_or_else(|| self.app_id());
        let cand_secret = app_secret.clone().unwrap_or_else(|| self.app_secret());
        let cand_target = target_id.clone().unwrap_or_else(|| self.target_id());
        let cand_type = target_type
            .clone()
            .unwrap_or_else(|| self.target_type().to_ascii_lowercase());
        if cand_enabled {
            if cand_app_id.is_empty() {
                return Err(msg("启用前必须填写 QQ 机器人 AppID"));
            }
            if cand_secret.is_empty() {
                return Err(msg("启用前必须填写 QQ 机器人 AppSecret"));
            }
            if cand_target.is_empty() && cand_type != "bind" {
                return Err(msg("启用前必须填写目标群 / 用户 / 频道 ID（或选择自动绑定）"));
            }
        }

        let mut credentials_changed = false;
        let mut writes = Vec::new();
        {
            let mut ov = self.ov.lock().unwrap();
            if let Some(b) = enabled {
                ov.enabled = Some(b);
                writes.push(("enabled".into(), b.to_string()));
            }
            if let Some(v) = app_id {
                credentials_changed = true;
                ov.app_id = Some(v.clone());
                writes.push(("app_id".into(), v));
            }
            if let Some(v) = app_secret {
                credentials_changed = true;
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
        }
        if credentials_changed {
            self.token.lock().unwrap().take();
        }
        Ok(writes)
    }

    /// 自动绑定目标：`bind` 模式收到首条入站事件后更新运行期目标并返回要写盘的键值对。
    pub(crate) fn bind_target(&self, target_type: &str, target_id: &str) -> Vec<(String, String)> {
        let tt = parse_target_type(target_type);
        let mut ov = self.ov.lock().unwrap();
        ov.target_type = Some(tt.to_string());
        ov.target_id = Some(target_id.to_string());
        vec![
            ("target_type".into(), tt.to_string()),
            ("target_id".into(), target_id.to_string()),
        ]
    }

    /// 记录一条入站消息，建立被动回复上下文（`msg_seq` 从 1 重新计数）。
    pub(crate) fn record_inbound(&self, target_type: &str, target_id: &str, msg_id: &str) {
        if msg_id.trim().is_empty() {
            return;
        }
        *self.inbound.lock().unwrap() = Some(InboundContext {
            target_type: target_type.to_string(),
            target_id: target_id.to_string(),
            msg_id: msg_id.to_string(),
            expires_at: Instant::now() + Duration::from_secs(PASSIVE_REPLY_WINDOW_SECS),
            next_seq: 1,
        });
    }

    pub(crate) fn has_passive_slot(&self) -> bool {
        let guard = self.inbound.lock().unwrap();
        let Some(ctx) = guard.as_ref() else {
            return false;
        };
        if Instant::now() >= ctx.expires_at || ctx.next_seq > MAX_PASSIVE_SEQ {
            return false;
        }
        let want_type = parse_target_type(&self.target_type());
        let want_id = self.target_id();
        ctx.target_type == want_type && ctx.target_id == want_id
    }

    fn next_passive(&self) -> Option<(String, u32)> {
        let mut guard = self.inbound.lock().unwrap();
        let ctx = guard.as_mut()?;
        if Instant::now() >= ctx.expires_at || ctx.next_seq > MAX_PASSIVE_SEQ {
            return None;
        }
        let want_type = parse_target_type(&self.target_type());
        let want_id = self.target_id();
        if ctx.target_type != want_type || ctx.target_id != want_id {
            return None;
        }
        let seq = ctx.next_seq;
        ctx.next_seq += 1;
        Some((ctx.msg_id.clone(), seq))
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
        // 锁顺序固定为 token → ov：apply_set 改凭据时先更新 ov 并释放，再清 token，
        // 不会反向持 ov 等 token，因此这里持 token 读 ov 既安全又能避免换凭据竞态。
        let mut cache = self.token.lock().unwrap();
        if let Some(t) = cache.as_ref() {
            if Instant::now() < t.valid_until {
                return Ok(t.value.clone());
            }
        }
        let app_id = self.app_id();
        let app_secret = self.app_secret();
        let body = token_payload(&app_id, &app_secret).to_string();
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

    /// 每次尝试都领取一个新的 `(msg_id, msg_seq)` 被动回复槽位并发送。
    fn post_passive(&self, make_payload: impl Fn(u32) -> Value) -> Result<()> {
        let url = message_url(&self.api_base, &self.target_type(), &self.target_id());
        let mut last_err = String::new();
        for attempt in 1..=SEND_RETRIES {
            let Some((msg_id, seq)) = self.next_passive() else {
                return Err(msg(
                    "QQ 平台已停止主动消息推送，需要被动回复上下文：请先在 QQ 中给机器人发送一条消息",
                ));
            };
            let mut payload = make_payload(seq);
            payload["msg_id"] = serde_json::json!(msg_id);
            payload["msg_seq"] = serde_json::json!(seq);
            let body = payload.to_string();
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
        self.post_passive(|seq| text_payload(content, seq as u64))
    }

    fn send_markdown_once(&self, content: &str) -> Result<()> {
        let kb = keyboard_json(&self.admin_url());
        let first = self.post_passive(|seq| markdown_payload(content, seq as u64, kb.as_ref()));
        match first {
            Ok(()) => {
                *self.md_cooldown.lock().unwrap() = None;
                Ok(())
            }
            Err(e) if kb.is_some() => {
                log::warn!("QQ Markdown（含键盘）发送失败，去掉键盘重试: {e}");
                match self.post_passive(|seq| markdown_payload(content, seq as u64, None)) {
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

    /// 发送一条被动回复消息（`throttled=false` 时跳过通道节流，供测试/命令回复使用）。
    pub fn send_text_message(&self, md: &str, plain: &str, throttled: bool) -> Result<()> {
        if !self.enabled() {
            return Err(msg("QQ 机器人未启用"));
        }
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

    /// 发送测试消息：必须先有来自 QQ 的入站消息（被动回复上下文）。
    pub fn send_test(&self) -> Result<()> {
        if !self.is_ready() {
            return Err(msg("尚未配置完整的 AppID / AppSecret / 目标 ID"));
        }
        if !self.has_passive_slot() {
            return Err(msg(
                "QQ 平台已停止主动消息推送：请先用 QQ 给机器人发送任意消息（如「状态」），5 分钟内再点测试",
            ));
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

    /// 定时状态巡检推送（仅在有被动回复槽位时发送，不排队堆积）。
    pub fn send_status(&self, plain: &str, md: &str) -> Result<()> {
        if !self.is_ready() {
            return Err(msg("QQ 机器人未启用或配置不完整"));
        }
        if !self.has_passive_slot() {
            return Err(msg(
                "没有被动回复上下文（等待用户在 QQ 中给机器人发消息以刷新窗口）",
            ));
        }
        let r = self.send_text_message(md, plain, true);
        self.record(&r, false);
        r
    }

    /// 开机首读短信时建立「已见基线」：启动快照里已存在的短信（含 `REC READ`
    /// 与未读的历史验证码）一律视为已处理，避免每次重启都把旧内容当新短信重推或
    /// 攒进待发队列。每个模组每进程只建一次基线；后续 `+CMTI` 触发的刷新照常推送。
    pub fn seed_startup_inbox(&self, modem_id: u32, list: &[Sms]) {
        let mut seeded = self.boot_seeded.lock().unwrap();
        if !seeded.insert(modem_id) {
            return;
        }
        let mut pushed = self.pushed.lock().unwrap();
        let seen = pushed.entry(modem_id).or_default();
        for s in list {
            let key = format!("{}|{}|{}", s.index, s.timestamp, s.number);
            if seen.len() >= PUSHED_MAX {
                seen.remove(0);
            }
            seen.push(key);
        }
    }

    /// 把新收到的短信推送到 QQ（去重 + 发送者过滤）；没有被动回复窗口时入队等待。
    pub fn push_new_sms(&self, modem_id: u32, list: &[Sms]) -> usize {
        if !self.enabled() || list.is_empty() {
            return 0;
        }
        if !self.is_ready() {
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
            if self.has_passive_slot() {
                let r = self.send_text_message(&md, &plain, true);
                self.record(&r, false);
                match r {
                    Ok(()) => sent += 1,
                    Err(e) => {
                        log::warn!("QQ 推送失败（模组 {modem_id}），转入待发队列: {e}");
                        self.queue_pending(PendingAlert { md, plain });
                    }
                }
            } else {
                self.queue_pending(PendingAlert { md, plain });
                log::info!("QQ 推送：暂无被动回复窗口，新短信已加入待发队列");
            }
        }
        if sent > 0 {
            log::info!("QQ 推送：已推送 {sent} 条新短信（模组 {modem_id}）");
        }
        sent
    }

    /// 有新的入站消息上下文后，按顺序补发待发队列（受 5 次回复上限约束）。
    pub fn flush_pending(&self) -> usize {
        if !self.enabled() {
            return 0;
        }
        let mut sent = 0usize;
        loop {
            if !self.has_passive_slot() {
                break;
            }
            let Some(item) = self.pending.lock().unwrap().pop_front() else {
                break;
            };
            let r = self.send_text_message(&item.md, &item.plain, true);
            self.record(&r, false);
            match r {
                Ok(()) => sent += 1,
                Err(e) => {
                    log::warn!("QQ 待发短信补发失败，保留队列头: {e}");
                    self.pending.lock().unwrap().push_front(item);
                    break;
                }
            }
        }
        sent
    }

    fn queue_pending(&self, alert: PendingAlert) {
        let mut q = self.pending.lock().unwrap();
        if q.len() >= PENDING_MAX {
            q.pop_front();
        }
        q.push_back(alert);
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap().len()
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
        // bind 模式允许目标 ID 为空（但 AppID / AppSecret 仍需齐全）
        assert!(c2
            .apply_set(&[
                ("enabled".into(), "1".into()),
                ("app_id".into(), "1".into()),
                ("app_secret".into(), "s".into()),
                ("target_type".into(), "bind".into()),
            ])
            .is_ok());
        assert!(c2.is_ready());
        assert_eq!(c2.target_id(), "");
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
    fn changing_app_id_invalidates_cached_token() {
        let c = QqClient::new(&cfg());
        *c.token.lock().unwrap() = Some(CachedToken {
            value: "old".into(),
            valid_until: Instant::now() + Duration::from_secs(60),
        });
        c.apply_set(&[("app_id".into(), "999".into())]).unwrap();
        assert!(c.token.lock().unwrap().is_none());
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
    fn passive_reply_slots_are_limited_and_match_target() {
        let c = QqClient::new(&cfg());
        assert!(!c.has_passive_slot());
        c.record_inbound("group", "OPENID", "m1");
        assert!(c.has_passive_slot());
        for seq in 1..=MAX_PASSIVE_SEQ {
            let (id, s) = c.next_passive().unwrap();
            assert_eq!(id, "m1");
            assert_eq!(s, seq);
        }
        assert!(!c.has_passive_slot());
        assert!(c.next_passive().is_none());
        // 目标不匹配的入站消息不能用于回复
        c.record_inbound("group", "OTHER", "m2");
        assert!(!c.has_passive_slot());
    }

    #[test]
    fn unsolicited_send_is_rejected_not_silently_successful() {
        let c = QqClient::new(&cfg());
        let err = c.send_test().unwrap_err().to_string();
        assert!(err.contains("主动消息"));
        assert!(!c.has_passive_slot());
        assert_eq!(c.sent_ok.load(Ordering::Relaxed), 0);
        // 未配置完整时给出更直接的配置错误
        let c2 = QqClient::new(&QqConfig::default());
        assert!(c2.send_test().unwrap_err().to_string().contains("配置完整"));
    }

    #[test]
    fn sms_without_context_is_queued_and_forbidden_sender_ignored() {
        let c = QqClient::new(&QqConfig {
            allowed_senders: "10086".into(),
            ..cfg()
        });
        let sms = Sms {
            index: "1".into(),
            status: "REC UNREAD".into(),
            number: "95588".into(),
            timestamp: "2026-12-22".into(),
            content: "hi".into(),
            ..Default::default()
        };
        assert_eq!(c.push_new_sms(0, &[sms]), 0);
        assert_eq!(c.pending_count(), 0);

        let sms2 = Sms {
            index: "2".into(),
            status: "REC UNREAD".into(),
            number: "10086".into(),
            timestamp: "2026-12-22".into(),
            content: "验证码 1234".into(),
            ..Default::default()
        };
        assert_eq!(c.push_new_sms(0, &[sms2]), 0);
        assert_eq!(c.pending_count(), 1);
    }

    #[test]
    fn failed_passive_send_requeues_sms_for_retry() {
        let c = QqClient::new(&QqConfig {
            allowed_senders: "10086".into(),
            max_per_minute: 1,
            ..cfg()
        });
        // 已有被动回复窗口，但通道节流已满 ⇒ 本次发送失败，应进入待发队列而不是静默丢弃
        c.record_inbound("group", "OPENID", "m1");
        c.send_window.lock().unwrap().push_back(Instant::now());
        let sms = Sms {
            index: "3".into(),
            status: "REC UNREAD".into(),
            number: "10086".into(),
            timestamp: "2026-12-22".into(),
            content: "失败重试".into(),
            ..Default::default()
        };
        assert_eq!(c.push_new_sms(0, std::slice::from_ref(&sms)), 0);
        assert_eq!(c.pending_count(), 1);
        // 同一条短信再次刷新不会重复入队（去重表已记录）
        assert_eq!(c.push_new_sms(0, &[sms]), 0);
        assert_eq!(c.pending_count(), 1);
    }

    #[test]
    fn bind_target_updates_runtime_target_only_for_bind() {
        let c = QqClient::new(&QqConfig {
            enabled: true,
            app_id: "1".into(),
            app_secret: "s".into(),
            target_type: "bind".into(),
            ..Default::default()
        });
        let w = c.bind_target("c2c", "USER_OPENID");
        assert!(w.iter().any(|(k, v)| k == "target_id" && v == "USER_OPENID"));
        assert_eq!(c.target_type(), "c2c");
        assert_eq!(c.target_id(), "USER_OPENID");
        assert!(c.is_ready());
    }

    #[test]
    fn startup_inbox_is_seeded_without_pushing_old_messages() {
        let c = QqClient::new(&cfg());
        let old_read = Sms {
            index: "1".into(),
            status: "REC READ".into(),
            number: "10086".into(),
            timestamp: "2026-12-20".into(),
            content: "过期验证码 1234".into(),
            ..Default::default()
        };
        let old_unread = Sms {
            index: "2".into(),
            status: "REC UNREAD".into(),
            number: "10086".into(),
            timestamp: "2026-12-21".into(),
            content: "历史通知".into(),
            ..Default::default()
        };
        c.seed_startup_inbox(0, &[old_read.clone(), old_unread.clone()]);
        assert_eq!(c.push_new_sms(0, &[old_read, old_unread]), 0);
        assert_eq!(c.pending_count(), 0);

        // 启动后新到的短信照常入队；重复 seed 不覆盖已见记录
        let fresh = Sms {
            index: "3".into(),
            status: "REC UNREAD".into(),
            number: "10086".into(),
            timestamp: "2026-12-22".into(),
            content: "新验证码 5678".into(),
            ..Default::default()
        };
        c.seed_startup_inbox(0, std::slice::from_ref(&fresh));
        assert_eq!(c.push_new_sms(0, std::slice::from_ref(&fresh)), 0);
        assert_eq!(c.pending_count(), 1);
        assert_eq!(c.push_new_sms(0, &[fresh]), 0);
        assert_eq!(c.pending_count(), 1);
    }
}
