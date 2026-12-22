//! 运行期状态与发送：配置覆盖、增量去重、Webhook 推送与测试。
//!
//! 发送走 `crate::wechat::transport::post_json`（同一条经 curl 发 HTTPS 的薄传输层，
//! 调用方在 `spawn_blocking_detached` 里执行，不占异步线程）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde::Serialize;

use crate::config::ForwardConfig;
use crate::error::{msg, Result};
use crate::modem::model::Sms;

use crate::wechat::{sender_allowed, transport};

use super::{
    mask_url, render_json_template, valid_url, ForwardSendRecord, ForwardVars, DEFAULT_TEMPLATE,
};

const PUSHED_MAX: usize = 200;
const HTTP_TIMEOUT: u64 = 15;

#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub enabled: Option<bool>,
    pub url: Option<String>,
    pub template: Option<String>,
    pub allowed_senders: Option<String>,
    pub status_push_minutes: Option<u32>,
}

/// 给页面看的视图（`GET /api/forward`）—— 不回传完整 URL query（可能带 token）。
#[derive(Debug, Clone, Serialize)]
pub struct ForwardView {
    pub enabled: bool,
    pub configured: bool,
    /// 掩码后的地址（不含 query token）
    pub url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url_mask: String,
    pub template: String,
    pub allowed_senders: String,
    pub status_push_minutes: u32,
    pub default_template: String,
    pub transport_ok: bool,
    pub sent_ok: u64,
    pub sent_fail: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_send: Option<ForwardSendRecord>,
}

pub struct ForwardClient {
    cfg: ForwardConfig,
    ov: Mutex<Overrides>,
    pushed: Mutex<HashMap<u32, Vec<String>>>,
    last_send: Mutex<Option<ForwardSendRecord>>,
    sent_ok: AtomicU64,
    sent_fail: AtomicU64,
}

impl ForwardClient {
    pub fn new(cfg: &ForwardConfig) -> Self {
        Self {
            cfg: cfg.clone(),
            ov: Mutex::new(Overrides::default()),
            pushed: Mutex::new(HashMap::new()),
            last_send: Mutex::new(None),
            sent_ok: AtomicU64::new(0),
            sent_fail: AtomicU64::new(0),
        }
    }

    fn enabled(&self) -> bool {
        self.ov.lock().unwrap().enabled.unwrap_or(self.cfg.enabled)
    }

    fn url(&self) -> String {
        self.ov
            .lock()
            .unwrap()
            .url
            .clone()
            .unwrap_or_else(|| self.cfg.url.clone())
            .trim()
            .to_string()
    }

    fn template(&self) -> String {
        let t = self
            .ov
            .lock()
            .unwrap()
            .template
            .clone()
            .unwrap_or_else(|| self.cfg.template.clone());
        if t.trim().is_empty() {
            DEFAULT_TEMPLATE.to_string()
        } else {
            t
        }
    }

    fn allowed_senders(&self) -> String {
        self.ov
            .lock()
            .unwrap()
            .allowed_senders
            .clone()
            .unwrap_or_else(|| self.cfg.allowed_senders.clone())
    }

    pub fn status_push_minutes(&self) -> u32 {
        self.ov
            .lock()
            .unwrap()
            .status_push_minutes
            .unwrap_or(self.cfg.status_push_minutes)
            .min(1440)
    }

    pub fn is_ready(&self) -> bool {
        self.enabled() && !self.url().is_empty()
    }

    pub fn view(&self) -> ForwardView {
        let url = self.url();
        let mask = mask_url(&url);
        ForwardView {
            enabled: self.enabled(),
            configured: !url.is_empty(),
            url: mask.clone(),
            url_mask: mask,
            template: self.template(),
            allowed_senders: self.allowed_senders(),
            status_push_minutes: self.status_push_minutes(),
            default_template: DEFAULT_TEMPLATE.to_string(),
            transport_ok: transport::available(),
            sent_ok: self.sent_ok.load(Ordering::Relaxed),
            sent_fail: self.sent_fail.load(Ordering::Relaxed),
            last_send: self.last_send.lock().unwrap().clone(),
        }
    }

    /// 应用 `/api/forward/set`（内存覆盖 + 返回要写盘的键值对）。
    pub fn apply_set(&self, params: &[(String, String)]) -> Result<Vec<(String, String)>> {
        // 先整体校验，任何一项不合法都不应用（避免半套配置生效）
        let mut enabled: Option<bool> = None;
        let mut url: Option<String> = None;
        let mut template: Option<String> = None;
        let mut senders: Option<String> = None;
        let mut status_minutes: Option<u32> = None;
        for (k, v) in params {
            match k.as_str() {
                "enabled" => enabled = Some(v == "1" || v == "true" || v == "on"),
                "url" => {
                    let u = v.trim().to_string();
                    if !u.is_empty() && !valid_url(&u) {
                        return Err(msg(
                            "Webhook 地址必须是 http:// 或 https:// 开头、不带空白的有效地址",
                        ));
                    }
                    url = Some(u);
                }
                "template" => {
                    let t = if v.trim().is_empty() {
                        DEFAULT_TEMPLATE.to_string()
                    } else {
                        v.clone()
                    };
                    // 用空变量先校验模板本身是合法 JSON
                    render_json_template(&t, &ForwardVars::default())
                        .map_err(msg)?;
                    template = Some(t);
                }
                "allowed_senders" => senders = Some(v.clone()),
                "status_push_minutes" => {
                    let n: u32 = v
                        .trim()
                        .parse()
                        .map_err(|_| msg("定时状态推送间隔必须是 0~1440 的整数（分钟）"))?;
                    if n > 1440 {
                        return Err(msg("定时状态推送间隔不能超过 1440 分钟"));
                    }
                    status_minutes = Some(n);
                }
                _ => {}
            }
        }
        let mut ov = self.ov.lock().unwrap();
        let mut writes = Vec::new();
        if let Some(b) = enabled {
            ov.enabled = Some(b);
            writes.push(("enabled".into(), b.to_string()));
        }
        if let Some(u) = url {
            ov.url = Some(u.clone());
            writes.push(("url".into(), u));
        }
        if let Some(t) = template {
            ov.template = Some(t.clone());
            writes.push(("template".into(), t));
        }
        if let Some(s) = senders {
            ov.allowed_senders = Some(s.clone());
            writes.push(("allowed_senders".into(), s));
        }
        if let Some(m) = status_minutes {
            ov.status_push_minutes = Some(m);
            writes.push(("status_push_minutes".into(), m.to_string()));
        }
        Ok(writes)
    }

    fn record(&self, r: &Result<()>, test: bool) {
        match r {
            Ok(()) => self.sent_ok.fetch_add(1, Ordering::Relaxed),
            Err(_) => self.sent_fail.fetch_add(1, Ordering::Relaxed),
        };
        *self.last_send.lock().unwrap() = Some(ForwardSendRecord {
            at: crate::logging::timestamp(),
            ok: r.is_ok(),
            msg: match r {
                Ok(()) => String::new(),
                Err(e) => e.to_string(),
            },
            test,
        });
    }

    fn post(&self, url: &str, body: &str) -> Result<()> {
        let resp = transport::post_json(url, Some(body), HTTP_TIMEOUT)?;
        // HTTP 层成功即算送达；部分服务会回 200 空 body
        log::debug!("Webhook 返回 {} 字节", resp.len());
        Ok(())
    }

    /// 发一条测试消息（`POST /api/forward/test`）。
    pub fn send_test(&self) -> Result<()> {
        let url = self.url();
        if url.is_empty() {
            return Err(msg("尚未配置 Webhook 地址"));
        }
        let vars = ForwardVars::single(
            "测试模组",
            "10086",
            &crate::logging::timestamp(),
            "这是一条来自 modemd 的测试消息，说明 Webhook 转发链路已打通。",
        );
        let body = render_json_template(&self.template(), &vars).map_err(msg)?;
        let r = self.post(&url, &body);
        self.record(&r, true);
        if r.is_ok() {
            log::info!("Webhook 转发：测试消息已发送（{}）", mask_url(&url));
        }
        r
    }

    /// 定时状态巡检推送：复用用户配置的 JSON 模板（`{number}` 填「状态巡检」）。
    pub fn send_status(&self, title: &str, summary: &str) -> Result<()> {
        if !self.is_ready() {
            return Err(msg("Webhook 未启用或尚未配置地址"));
        }
        let url = self.url();
        let vars = ForwardVars::single(
            title,
            "状态巡检",
            &crate::logging::timestamp(),
            summary,
        );
        let body = render_json_template(&self.template(), &vars).map_err(msg)?;
        let r = self.post(&url, &body);
        self.record(&r, false);
        r
    }

    /// 把新到的短信转发出去（只发未推过的，且过了发送者过滤），返回成功条数。
    pub fn push_new_sms(&self, modem_id: u32, list: &[Sms]) -> usize {
        if !self.enabled() || list.is_empty() {
            return 0;
        }
        let url = self.url();
        if url.is_empty() {
            log::debug!("Webhook 转发：未配置地址，跳过");
            return 0;
        }
        let allowed = self.allowed_senders();
        let mut fresh: Vec<&Sms> = Vec::new();
        {
            let mut pushed = self.pushed.lock().unwrap();
            let seen = pushed.entry(modem_id).or_default();
            for s in list {
                // 发件归档/重读出来的旧条目不用再推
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
        let tpl = self.template();
        let label = format!("模组 {modem_id}");
        let mut sent = 0usize;
        for s in &fresh {
            let vars = ForwardVars::single(&label, &s.number, &s.timestamp, &s.content);
            let body = match render_json_template(&tpl, &vars) {
                Ok(b) => b,
                Err(e) => {
                    log::warn!("Webhook 转发跳过（模组 {modem_id}）: {e}");
                    continue;
                }
            };
            let r = self.post(&url, &body);
            self.record(&r, false);
            match r {
                Ok(()) => sent += 1,
                Err(e) => log::warn!("Webhook 转发失败（模组 {modem_id}）: {e}"),
            }
        }
        if sent > 0 {
            log::info!("Webhook 转发：已推送 {sent} 条新短信（模组 {modem_id}）");
        }
        sent
    }
}
