//! 短信访问密码（可选）。
//!
//! Go 版默认启用（密码 `password`），但当前 LuCI 页面没有解锁表单 ——
//! 默认加锁会把短信页直接锁死。所以这里保留**完整后端能力**、默认关闭：
//! `[sms] sms_password` 非空才启用；启用后：
//!
//! - `POST /api/sms/auth {password}` → `{token}`（1 小时有效）
//! - `POST /api/sms/lock` → 立即失效所有已发 token
//! - `POST /api/sms/password {password}` → 运行期改密码（空 = 关闭锁）
//! - `sms/read|delete|send` 与 WS 的 `sms_read|sms_delete|sms_send` 都要 `sms_token`
//!
//! token 由 sha1(时间 + pid + 计数器) 生成：不需要引入 rand，且不可从密码反推。
//! 失败按 IP 限流（与登录同一窗口口径：60 秒 5 次）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sha1::{Digest, Sha1};

use crate::config::Config;

/// token 有效期。
const TOKEN_TTL: Duration = Duration::from_secs(3600);
/// 同 IP 失败窗口。
const FAIL_WINDOW: Duration = Duration::from_secs(60);
const FAIL_MAX: u32 = 5;

#[derive(Default)]
struct Inner {
    /// (token, 过期时刻)
    token: Option<(String, Instant)>,
    /// 运行期改过的密码（None = 用配置）
    password: Option<String>,
    /// IP → (窗口起点, 次数)
    fails: HashMap<String, (Instant, u32)>,
}

pub struct SmsAuth {
    inner: Mutex<Inner>,
    seq: AtomicU64,
}

impl Default for SmsAuth {
    fn default() -> Self {
        Self::new()
    }
}

impl SmsAuth {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            seq: AtomicU64::new(0),
        }
    }

    /// 当前生效的密码（运行期覆盖优先）。
    fn password(&self, cfg: &Config) -> String {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.password
            .clone()
            .unwrap_or_else(|| cfg.sms.sms_password.trim().to_string())
    }

    /// 是否启用短信锁（密码非空）。
    pub fn required(&self, cfg: &Config) -> bool {
        !self.password(cfg).is_empty()
    }

    /// 校验密码并发一个 token；失败返回错误文案（已做 IP 限流）。
    pub fn verify(&self, cfg: &Config, ip: &str, password: &str) -> Result<String, String> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if let Some((start, n)) = g.fails.get(ip) {
            if now.saturating_duration_since(*start) < FAIL_WINDOW && *n >= FAIL_MAX {
                let left = FAIL_WINDOW
                    .saturating_sub(now.saturating_duration_since(*start))
                    .as_secs()
                    + 1;
                return Err(format!("短信密码错误次数过多，请 {left} 秒后再试"));
            }
        }
        let want = g
            .password
            .clone()
            .unwrap_or_else(|| cfg.sms.sms_password.trim().to_string());
        if want.is_empty() {
            return Err("短信锁未启用".to_string());
        }
        if password != want {
            let e = g.fails.entry(ip.to_string()).or_insert((now, 0));
            if now.saturating_duration_since(e.0) >= FAIL_WINDOW {
                *e = (now, 1);
            } else {
                e.1 = e.1.saturating_add(1);
            }
            return Err("短信密码不正确".to_string());
        }
        g.fails.remove(ip);
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let mut h = Sha1::new();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        h.update(nanos.to_le_bytes());
        h.update(std::process::id().to_le_bytes());
        h.update(n.to_le_bytes());
        h.update(want.as_bytes());
        let token = format!("{:x}", h.finalize());
        g.token = Some((token.clone(), now + TOKEN_TTL));
        Ok(token)
    }

    /// token 是否有效（未启用锁时恒 true）。
    pub fn valid(&self, cfg: &Config, token: &str) -> bool {
        if !self.required(cfg) {
            return true;
        }
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &g.token {
            Some((t, exp)) if t == token => Instant::now() < *exp,
            _ => false,
        }
    }

    /// 立即失效当前 token（登出短信）。
    pub fn lock(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .token = None;
    }

    /// 运行期改密码（空串 = 关闭锁；改后旧 token 一律失效）。
    pub fn set_password(&self, pw: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.password = Some(pw.trim().to_string());
        g.token = None;
        g.fails.clear();
    }
}

/// 请求是否被短信锁挡住；返回 `Some(错误文案)` 表示拒绝。
pub fn deny(
    state: &crate::http::AppState,
    params: &HashMap<String, String>,
) -> Option<String> {
    if !state.smsauth.required(&state.cfg) {
        return None;
    }
    let token = params
        .get("sms_token")
        .or_else(|| params.get("token"))
        .map(String::as_str)
        .unwrap_or("");
    if state.smsauth.valid(&state.cfg, token) {
        None
    } else {
        Some("短信已加锁，请先调用 POST /api/sms/auth 解锁".to_string())
    }
}

/// WS 侧：只给了 token 字符串。
pub fn deny_token(state: &crate::http::AppState, token: &str) -> bool {
    !state.smsauth.valid(&state.cfg, token)
}

/// 请求来源 IP（限流键）。
pub fn ip_key(req: &crate::http::Request) -> String {
    req.remote_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn cfg_with(pw: &str) -> Config {
        let mut c = Config::default();
        c.sms.sms_password = pw.to_string();
        c
    }

    #[test]
    fn disabled_by_default() {
        let a = SmsAuth::new();
        let c = Config::default();
        assert!(!a.required(&c));
        assert!(a.valid(&c, ""));
        assert!(a.verify(&c, "1.2.3.4", "").is_err());
    }

    #[test]
    fn password_issues_usable_token() {
        let a = SmsAuth::new();
        let c = cfg_with("s3cret");
        assert!(a.required(&c));
        assert!(!a.valid(&c, ""));
        let t = a.verify(&c, "1.2.3.4", "s3cret").unwrap();
        assert!(a.valid(&c, &t));
        assert!(!a.valid(&c, "deadbeef"));
        a.lock();
        assert!(!a.valid(&c, &t));
    }

    #[test]
    fn failures_are_limited_and_success_resets() {
        let a = SmsAuth::new();
        let c = cfg_with("pw");
        for _ in 0..FAIL_MAX {
            assert!(a.verify(&c, "9.9.9.9", "bad").is_err());
        }
        // 第 6 次即使密码正确也被限流
        assert!(a.verify(&c, "9.9.9.9", "pw").is_err());
        // 换 IP 不受影响
        assert!(a.verify(&c, "8.8.8.8", "pw").is_ok());
    }

    #[test]
    fn runtime_password_replaces_config_and_invalidates_tokens() {
        let a = SmsAuth::new();
        let c = cfg_with("old");
        let t = a.verify(&c, "1.1.1.1", "old").unwrap();
        a.set_password("new");
        assert!(!a.valid(&c, &t));
        assert!(a.verify(&c, "1.1.1.1", "old").is_err());
        assert!(a.verify(&c, "1.1.1.1", "new").is_ok());
        a.set_password("");
        assert!(!a.required(&c));
    }
}
