//! `[sms]` 段：短信存储区偏好。
//!
//! 只有一项：`sms_memory`（`SM` / `ME` / `MT`）。它由 `POST /api/sms/storage`
//! 在切换成功后写回，进程启动后**第一次读短信时**应用到模组（见
//! `Modem::apply_sms_memory_pref`）—— 不放在发现阶段，避免对每台模组都多发
//! 一条 `AT+CPMS`（有的固件不支持 `ME`/`MT`，发现阶段失败会刷一屏 warn）。

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SmsConfig {
    /// 期望的存储区（空 = 不干预，沿用模组当前值）。
    pub sms_memory: String,
    /// 短信访问密码（空 = 不启用短信锁；与 Go 版「默认启用」不同：
    /// 当前 LuCI 页面没有解锁入口，默认加锁会把短信页锁死）。
    ///
    /// 启用后 `sms/read|delete|send` 与 WS 的短信指令都要求
    /// `POST /api/sms/auth` 换来的 `sms_token`。
    pub sms_password: String,
}

impl Default for SmsConfig {
    fn default() -> Self {
        Self {
            sms_memory: "SM".to_string(),
            sms_password: String::new(),
        }
    }
}
