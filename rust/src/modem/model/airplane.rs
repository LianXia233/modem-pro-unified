//! 飞行模式（`GET /api/airplane`）。
//!
//! 判据只有 `AT+CFUN?`：`+CFUN: 4` = 飞行模式（射频关闭），`1` = 正常在线。
//! 个别机型（如 F50）未提供该指令，则 `supported=false`，界面隐藏开关。

use serde::Serialize;

use super::super::at::{csv, extract_field, is_ok, Prio};
use super::modem::Modem;
use crate::modem::vendor::Vendor;

/// 「该机型不支持关射频」的统一说明（执行报错与定时器预检共用一句，别写岔）。
pub fn airplane_blocked_reason() -> &'static str {
    "该机型不支持关闭射频（关掉会连设备自身的管理页 / 内网一起断）"
}

/// 广和通（尤其 FM160 这类「数据呼叫归主机侧拨号器」的模组）**不能开**飞行模式。
///
/// 2026-10-13 真机实测（H29K + FM160-CN）：`AT+CFUN=4` 之后 AT 口不再响应 →
/// `is_running()` 掉成 false → 自动组网循环每轮提前 return → 主机侧拨号器
/// 永远拉不起来，表现为「IPv6 掉了、整机没网，必须重启 modemd」。
/// 只挡「开」的方向：`AT+CFUN=1` 是恢复手段，不存在被改回去的问题。
pub const FIBOCOM_BLOCK: &str =
    "本机型不支持开飞行模式：实测 AT+CFUN=4 后本模组 AT 口不再响应，     会让自动组网卡死、必须重启 modemd 才能恢复。要断网请用「断开」";

/// 展锐 SIPC（中兴 F50 / UMS9620）通道前缀：模组射频就是整机唯一上行。
const SIPC_PREFIX: &str = "stty_nr";

/// 裸 AT 口路径是否属于展锐 SIPC 通道。
pub fn is_sipc_at_port(port: &str) -> bool {
    let base = port.rsplit(['/', '\\']).next().unwrap_or(port);
    base.starts_with(SIPC_PREFIX)
}

/// 飞行模式状态。
#[derive(Debug, Clone, Serialize)]
pub struct Airplane {
    pub supported: bool,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
}

impl Modem {
    /// 这台模组为什么不能「开」飞行模式（能用返回 `None`）。
    ///
    /// 判定放在 `airplane()` / `set_airplane()` 两处入口，保证页面展示的
    /// `supported/reason` 与真正下发前的拦截永远一致。
    pub fn airplane_blocked_reason(&self) -> Option<&'static str> {
        if self.vendor() == Vendor::Fibocom {
            return Some(FIBOCOM_BLOCK);
        }
        if is_sipc_at_port(&self.port()) {
            return Some(airplane_blocked_reason());
        }
        None
    }

    /// 读取飞行模式状态。
    pub fn airplane(&self) -> Airplane {
        if let Some(reason) = self.airplane_blocked_reason() {
            return Airplane {
                supported: false,
                enabled: false,
                reason: Some(reason.to_string()),
                raw: None,
            };
        }
        let resp = self
            .with_at_prio(Prio::Data, |p| p.command("AT+CFUN?", self.cmd_timeout))
            .unwrap_or_default();
        if is_ok(&resp) {
            if let Some(level) = parse_cfun(&resp) {
                return Airplane {
                    supported: true,
                    enabled: level == 4,
                    reason: None,
                    raw: Some(resp.trim().to_string()),
                };
            }
        }
        Airplane {
            supported: false,
            enabled: false,
            reason: Some("固件未提供 AT+CFUN? 查询".to_string()),
            raw: Some(resp.trim().to_string()),
        }
    }
}

/// `+CFUN: <fun>` → 功能级别。
pub fn parse_cfun(resp: &str) -> Option<i32> {
    let field = extract_field(resp, "+CFUN")?;
    csv(&field).first()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::{is_sipc_at_port, parse_cfun};

    #[test]
    fn cfun_levels() {
        assert_eq!(parse_cfun("+CFUN: 1\r\nOK"), Some(1));
        assert_eq!(parse_cfun("+CFUN: 4\r\nOK"), Some(4));
        assert_eq!(parse_cfun("ERROR"), None);
    }

    #[test]
    fn sipc_ports_are_recognised() {
        assert!(is_sipc_at_port("/dev/stty_nr2"));
        assert!(is_sipc_at_port("stty_nr0"));
        assert!(!is_sipc_at_port("/dev/ttyUSB2"));
        assert!(!is_sipc_at_port("/dev/mhi_DUN0"));
    }
}
