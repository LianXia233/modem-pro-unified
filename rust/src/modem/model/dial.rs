//! 拨号上网域（`/api/dial` 一族）：USB 类型识别、拨号方式表、拨号状态机与链路阶段。
//!
//! 本文件承担三件事：
//!
//!   · 认类型 —— USB 类型（usbnet 取值）决定**谁来拨号**：QMI / MBIM 的数据呼叫
//!     归主机侧拨号器（本项目由 modemd 托管，见 `runtime/dialer/`），ECM / RNDIS /
//!     NCM 走模组侧 AT 激活 PDP（含厂商私有数据通道指令，表在 `vendor::datacall`）；
//!   · 拨号与挂断 —— 逐步记录 [`DialStep`]，失败也把状态带回去（页面要显示「卡在哪一步」）；
//!   · 看状态 —— `state` 回答「拨号任务进行到哪了」，`phase` 回答「网络真的通了吗」，
//!     两者分工见 [`PHASE_IDLE`] 一带常量的注释。
//!
//! **不在本文件**的三件事（别在这里找）：
//!   · 失败重试退避 —— `runtime/dialer::retry_delay`（5/10/20/40/60s）；
//!     自动重拨的失败退避在 `runtime/dialer`（统一退避表，AT 30→300s）；
//!   · 主机侧接口/路由的创建与清理 —— `netprov::provision`、`netprov::route`；
//!   · QMI / MBIM 会话本身 —— `runtime/dialer::native`。
//!
//! ⚠️ 一台模组的多个 tty（`Modem::set_ttys`）与各自绑定的窗口是另一套东西，
//! 本文件只读 **当前在用的那一个 AT 口**（`Modem::port()`）。

use std::time::{Duration, Instant};

use serde::Serialize;

use crate::error::{msg, Result};
use crate::logging::{rfc3339, seconds_since, unix_now};

use super::super::at::{csv, extract_field, is_ok, Prio};
use super::addr;
use super::modem::Modem;
use super::params::{cgact_state, is_internal_apn, valid_apn, Context};
use super::regstate;
use crate::modem::sysfs;
use crate::modem::vendor::datacall;

// ---------- 拨号状态机 ----------

/// 未拨号（零值归一后的初始态）。
pub const DIAL_IDLE: &str = "idle";
/// 有数据网卡但没拿到地址（或地址已失效）。
pub const DIAL_DISCONNECTED: &str = "disconnected";
/// 正在断开（含主机侧拨号器收尾）。
pub const DIAL_DISCONNECTING: &str = "disconnecting";
/// 连数据网卡都没识别到 —— 状态未知，不是「未连接」。
///
/// 两者必须分开：`disconnected` 表示「模组在、链路没起来」（可以重拨），
/// `unknown` 表示「连该看哪块网卡都不知道」（多半是模组没插好 / 驱动没绑）。
pub const DIAL_UNKNOWN: &str = "unknown";
/// 拨号中。
pub const DIAL_DIALING: &str = "dialing";
/// 已连接。
pub const DIAL_CONNECTED: &str = "connected";
/// 拨号失败。
pub const DIAL_FAILED: &str = "failed";

// ---------------- 链路阶段（`DialState::phase`）----------------
//
// 「拨号成功」有三种完全不同的含义，以前只有一个 `state`：
//   ① 模组说 PDP 激活了（AT+CGACT=1 回 OK）；
//   ② 模组给了本机地址（AT+CGPADDR 有值）；
//   ③ 主机真的能经这块网卡发出去（网卡有地址 + 默认路由经它）。
// ①② 都满足而 ③ 不满足时（实测 FM350：主机网卡挂 169.254、无默认路由），
// 页面照样显示「已连接」，用户以为网络坏了。`phase` 把这三层拆开，
// `state` 保持不变（API 契约不动），前端按 phase 显示细分说明。
pub const PHASE_IDLE: &str = "idle";
pub const PHASE_DIALING: &str = "dialing";
/// 主机网卡还没起来（没找到网卡 / 网卡没拿到地址）。
pub const PHASE_IFACE: &str = "iface_pending";
/// 网卡有地址，但**按族判断**缺默认路由（v4 有地址却没有 v4 默认路由、
/// 或 v6 有地址却没有 v6 默认路由；被别的口抢了 / 没配）。
pub const PHASE_ROUTE: &str = "route_pending";
/// 网卡有地址且默认路由经它 —— 这才是用户体感里的「已连接」。
pub const PHASE_ONLINE: &str = "online";
pub const PHASE_FAILED: &str = "failed";

/// 连接态下的阶段判定（纯函数，便于单测）。
///
/// 三个布尔都要「事实」而不是「推断」：网卡在不在、有没有地址、默认路由走不走它。
/// 任何一层不满足都如实标出来 —— 排障方向完全不同：
/// `iface_pending` 去查 USB / 驱动 / hostnic，`route_pending` 去查 metric / netifd。
fn phase_for_connected(has_iface: bool, has_addr: bool, has_route: bool) -> &'static str {
    match (has_iface, has_addr, has_route) {
        (true, true, true) => PHASE_ONLINE,
        (true, true, false) => PHASE_ROUTE,
        _ => PHASE_IFACE,
    }
}

/// 阶段 → 人话（界面「链路阶段」一列）。
pub fn dial_phase_text(phase: &str) -> String {
    match phase {
        PHASE_IDLE => "未初始化".into(),
        PHASE_DIALING => "拨号执行中".into(),
        PHASE_IFACE => "数据会话已建立，主机网卡未就绪".into(),
        PHASE_ROUTE => "网卡有地址，但默认路由不经它".into(),
        PHASE_ONLINE => "网络就绪（地址 + 默认路由）".into(),
        PHASE_FAILED => "失败".into(),
        other => other.to_string(),
    }
}

/// 数据默认 cid（请求没带 cid 时用它）。
///
/// cid（PDP 上下文标识）的取值范围由 3GPP TS 27.007 的 `+CGDCONT` 规定，
/// 下限 1；上限写在固件里，多数 ≤ 11，本项目按 42 收口（见 [`valid_cid`]）。
///
/// ⚠️ 与上游口径不一致（**本次不改**，改了会动实机行为）：
/// QModem 按「厂商 × 平台」建议 cid —— 移远 LTE 平台与广和通 MTK 平台建议 3，
/// 其余建议 1（依据 QModem `modem_dial.sh:454-481` `get_platform_suggest_pdp_index`，
/// 同文件 :1337-1342 又注明 FM350 的 cid=3 是历史遗留、已建议改成用户自定）。
/// 本项目对所有平台一律 1：`hangup` / `dial_inner` 会复用拨号状态里已有的 cid，
/// 换默认值会让用户已经在线的链路在下次重拨时被搁在一边。
pub const DEFAULT_DATA_CID: i32 = 1;

/// 状态码 → 中文（页面「拨号上网」显示）。
pub fn dial_state_text(state: &str) -> String {
    match state {
        DIAL_DIALING => "拨号中",
        DIAL_CONNECTED => "已连接",
        DIAL_FAILED => "连接异常",
        DIAL_DISCONNECTED => "未连接",
        DIAL_DISCONNECTING => "正在断开",
        DIAL_UNKNOWN => "状态未知",
        _ => "未拨号",
    }
    .to_string()
}

/// cid 合法性（0~42，0 由调用方归一成默认 cid）。
pub fn valid_cid(cid: i32) -> bool {
    (0..=42).contains(&cid)
}

/// `Modem::dial_busy` 的 RAII 释放器（见 [`Modem::dial`]）。
///
/// 拨号流程里有多条 `?` 提前返回的路径；手工 `store(false)` 一旦漏一条
/// 或某处 panic，busy 就永远是 true，之后所有拨号都被拒到进程重启。
struct DialBusyGuard<'a> {
    flag: &'a std::sync::atomic::AtomicBool,
}

impl Drop for DialBusyGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// PDP 类型合法性（只认实测枚举出来的三种，PPP 不用于数据）。
pub fn valid_pdp_type(t: &str) -> bool {
    matches!(t.trim().to_uppercase().as_str(), "IP" | "IPV6" | "IPV4V6")
}

/// 清单登记的形态与「实际识别到的形态」不一致时，给一句可排查的说明。
///
/// 不拦截拨号：清单可能滞后于固件（用户自己用 `AT+QCFG="usbnet"` 切过模式），
/// 但必须让人看见「清单说 X、实际是 Y」—— 否则拨不通时只能瞎猜。
///
/// 返回 `None` = 一致，或清单里根本没这个型号（不在清单的型号不猜）。
pub fn shape_note(usb: &[String], pcie: &[String], kind: &str) -> Option<String> {
    let k = kind.trim().to_ascii_lowercase();
    if k.is_empty() {
        return None;
    }
    if usb.is_empty() && pcie.is_empty() {
        return None;
    }
    let hit = usb
        .iter()
        .chain(pcie.iter())
        .any(|m| m.trim().eq_ignore_ascii_case(&k));
    if hit {
        return None;
    }
    let list = |v: &[String]| {
        if v.is_empty() {
            "—".to_string()
        } else {
            v.join("/")
        }
    };
    Some(format!(
        "清单登记 USB={} PCIe={}，当前识别为 {}；按实际 USB 描述符继续拨号",
        list(usb),
        list(pcie),
        k
    ))
}

/// 拨号过程的一步（页面按顺序列出来，失败的那一步一眼能看到）。
#[derive(Debug, Clone, Serialize)]
pub struct DialStep {
    pub name: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub info: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub at: String,
}

/// 当前拨号状态（页面「拨号上网」显示它；WS 推送类型 `dial`）。
#[derive(Debug, Clone, Serialize, Default)]
pub struct DialState {
    pub modem_id: u32,
    pub state: String,
    pub state_text: String,
    /// 拨的是哪条 PDP 上下文（默认 [`DEFAULT_DATA_CID`](self::DEFAULT_DATA_CID)）。
    pub cid: i32,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub apn: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub pdp_type: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ipv4: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ipv6: String,

    /// 拨号时识别出的 USB 类型（见 [`Modem::usb_type`]），它决定主机侧怎么拨。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub type_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub host_setup: String,

    /// 主机侧网卡候选，**仅供参考**：同一台机器上别的网卡也可能命中命名规则。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub host_iface: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub host_ips: Vec<String>,

    #[serde(skip_serializing_if = "String::is_empty")]
    pub connected_at: String,
    pub elapsed_sec: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub last_error: String,
    /// 用户手动点过「断开」→ 自动组网就别再替他拨回来（尊重人的意思）。
    pub manual_stop: bool,
    /// 这条链路是谁拉起来的（排障关键）：
    /// `modemd` = 本程序下发的拨号；`netifd` = 路由器按 UCI 配置拉的；
    /// 空 = 没链路 / 判不出。
    ///
    /// 早先只有 `state`，于是「netifd 按 static 配置把 eth2 拉起来、本程序从没拨过号」
    /// 会被显示成「未拨号」——实际上网是通的。现在用实际地址判定，并标出来源。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub link_source: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<DialStep>,
    /// 链路阶段（细分说明，见 PHASE_* 常量）。
    ///
    /// 与 `state` 的分工：`state` 回答「拨号任务进行到哪了」（对外契约，
    /// 页面按它显示「已连接/未连接」）；`phase` 回答「网络真的通了吗」——
    /// 需要看主机网卡有没有地址、默认路由走不走它。空 = 旧快照，无此概念。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phase: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phase_text: String,
    /// 这次连接由哪个后端执行（新增的可选字段，旧前端不看它）：
    /// `at` = 模组侧 AT 配方（ECM/RNDIS/NCM/unknown）；`native-qmi` / `native-mbim`
    /// = 主机侧内置拨号器；空 = 没连过 / 不是本程序拨的（netifd 链路）。
    ///
    /// 与 `kind` 的分工：`kind` 说「模组是什么形态」，`backend` 说「谁在拨」——
    /// 同一台 qmi 模组，`kind=qmi` + `backend=native-qmi` 才是一对；
    /// 若 `kind=qmi` 而 `backend` 为空，说明会话还没建（或不由本程序管）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub backend: String,
    /// 这一轮为什么没拨 / 为什么被停（稳定代码，见 [`crate::runtime::dialer::gate`]）：
    /// `host_dial_off` / `dial_disabled` / `roaming` / `airplane` / `manual_stop` / `quota`；
    /// 协调器另外可能写 `sim_missing` / `no_service`（缓存判明没卡/未注册）/
    /// `no_apn`（MBIM 缺 APN，需用户配置）。
    ///
    /// 与 `last_error` 的分工：`last_error` 是短信式的说明（含文本），本字段是给
    /// 前端与 ubus 做**判断**用的 —— 例如只有 `manual_stop` 才该阻止自动重拨，
    /// 不能靠匹配中文短句。空 = 没有被策略停过（正常连接/重试中）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stop_reason: String,
}

impl DialState {
    /// 零值归一（没拨过号 → idle/未拨号）+ 重算「已连接多久」。
    pub fn normalized(mut self) -> Self {
        if self.state.is_empty() {
            self.state = DIAL_IDLE.to_string();
        }
        self.state_text = dial_state_text(&self.state);
        if self.state == DIAL_CONNECTED && !self.connected_at.is_empty() {
            self.elapsed_sec = seconds_since(&self.connected_at).unwrap_or(0) as i64;
        }
        self
    }
}

/// 一次拨号请求（HTTP 层与引擎共用）。
#[derive(Debug, Clone, Default)]
pub struct DialRequest {
    pub cid: i32,
    pub apn: String,
    pub pdp_type: String,
    /// 已激活的先断开再连，让刚写入的 APN 生效。
    pub reconnect: bool,
    /// 重新识别 USB 类型（不走缓存）。
    pub force: bool,
}

// ---------- USB 类型 → 拨号方式 ----------

/// 一种 USB 网卡类型（= `AT+QCFG="usbnet"` 的取值）对应的**拨号方式**。
///
/// `kind` 是归一化的协议名（qmi / ecm / mbim / rndis / ncm / unknown），
/// 界面与状态里用 `kind` 做判定，展示名用 `name`。
#[derive(Debug, Clone, Serialize)]
pub struct DialType {
    /// usbnet 取值，如 "1"。
    pub value: String,
    /// 展示名，如 "ECM"。
    pub name: String,
    /// 归一化协议名：qmi/ecm/mbim/rndis/ncm。
    pub kind: String,
    /// 主机内核里长什么样。
    pub protocol: String,
    /// 主机侧需要的驱动 / 拨号工具。
    pub host_driver: String,
    /// 主机侧要执行的拨号动作（照抄即可）。
    pub host_setup: String,
    /// 模组侧 AT 拨号（= 本页「拨号」按钮）是否够用。
    pub at_dial: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// 全部已知类型（页面用这份列表把当前取值翻成「该怎么拨」）。
pub fn dial_types() -> Vec<DialType> {
    vec![
        DialType {
            value: "0".into(),
            name: "QMI/NDIS".into(),
            kind: "qmi".into(),
            protocol: "rmnet（wwan0）".into(),
            host_driver: "qmi_wwan（或 qmi_wwan_q/f）+ modemd 内置 QMI 拨号；手工排障等价于 uqmi -d /dev/cdc-wdm0 --start-network；Windows 装高通或移远驱动".into(),
            host_setup: "主机侧拨号：modemd 自动发 QMI `WDS Start`（APN 来自「拨号上网」；QMAP 模组先发 WDA Set Data Format 并 Bind Mux），地址由 netifd 的 modem_pro（udhcpc）取；手工排障可用 uqmi -d /dev/cdc-wdm0 --start-network <APN>；Windows 由 WWAN 服务自动建立。".into(),
            at_dial: true,
            note: "高通原生协议，模组自己不发 DHCP；AT 侧激活 PDP 只代表模组这一端就绪。".into(),
        },
        DialType {
            value: "1".into(),
            name: "ECM".into(),
            kind: "ecm".into(),
            protocol: "cdc_ether（usb0 / eth1）".into(),
            host_driver: "Linux 内核自带 cdc_ether，免驱".into(),
            host_setup: "AT 侧拨号成功后在主机跑 DHCP：udhcpc -i usb0（OpenWrt：ifup usb0 / 建 usb0 接口设为 DHCP 客户端）。".into(),
            at_dial: true,
            note: "地址常由模组侧的 DHCP 下发；接口名以主机实际为准（usb0 / eth1 / enx…）。".into(),
        },
        DialType {
            value: "2".into(),
            name: "MBIM".into(),
            kind: "mbim".into(),
            protocol: "cdc_mbim（wwan0 + /dev/cdc-wdm0）".into(),
            host_driver: "cdc_mbim + modemd 内置 MBIM Basic Connect（Windows 自带 MBIM 类驱动）".into(),
            host_setup: "主机侧拨号：modemd 自己发 MBIM `OPEN → CONNECT → IP_CONFIGURATION`（**APN 必填**）。等价的手工命令：`umbim -d /dev/cdc-wdm0 connect`（netifd 的 mbim.sh 用的就是它）。".into(),
            at_dial: false,
            note: "MBIM 是微软标准，一套会话里既有拨号也有 IP 配置指令；模组的 DHCP 服务器通常也在链路上，所以 udhcpc 能拿到同一份地址。⚠️ 模组只有**一个**数据承载：模组侧先激活过 PDP 的话，MBIM_CID_CONNECT 会被拒（Status=2），得先把它收掉。".into(),
        },
        DialType {
            value: "3".into(),
            name: "RNDIS".into(),
            kind: "rndis".into(),
            protocol: "rndis_host（usb0 / eth1）".into(),
            host_driver: "Windows 免驱；Linux 需 rndis_host（部分固件兼容性一般）".into(),
            host_setup: "同 ECM：AT 侧拨号成功后在主机对该网卡跑 DHCP 即可。".into(),
            at_dial: true,
            note: "经典 USB 网卡，兼容性广但性能一般。".into(),
        },
        DialType {
            value: "5".into(),
            name: "NCM".into(),
            kind: "ncm".into(),
            protocol: "cdc_ncm（wwan0 / usb0）".into(),
            host_driver: "cdc_ncm + cdc_ether（Linux 自带；OpenWrt 装 kmod-usb-net-cdc-ncm）".into(),
            host_setup: "同 ECM：AT 侧拨号成功后在主机对该网卡跑 DHCP 即可。".into(),
            at_dial: true,
            note: "高速 USB 网络，带宽比 ECM/RNDIS 高。".into(),
        },
    ]
}

/// usbnet 取值 → 归一化协议名（表外/空值都是 unknown）。
pub fn dial_kind_of(value: &str) -> String {
    match value.trim() {
        "0" => "qmi",
        "1" => "ecm",
        "2" => "mbim",
        "3" => "rndis",
        "5" => "ncm",
        _ => "unknown",
    }
    .to_string()
}

/// 把**本机取值表里的展示名**归一成协议名。
///
/// 为什么需要它：各家的 usbnet 取值完全不同 —— 移远 `0` 是 QMI，而广和通 `32` 才是
/// QMI（`AT+GTUSBMODE` 那套）。DialTypes 表是按**移远取值**做 key 的，所以跨厂商时
/// 必须先按名字认出协议，再用协议查表。
pub fn dial_kind_from_name(name: &str) -> String {
    let s = name.trim().to_lowercase();
    if s.is_empty() {
        return String::new();
    }
    // ⚠️ rndis 必须排在 ndis 前面："RNDIS" 里就含 "ndis"，
    // 否则 RNDIS 会被判成 QMI（实测踩过）
    if s.contains("rndis") {
        return "rndis".into();
    }
    if s.contains("mbim") {
        return "mbim".into();
    }
    if s.contains("ecm") {
        return "ecm".into();
    }
    if s.contains("ncm") {
        return "ncm".into();
    }
    if s.contains("qmi") || s.contains("ndis") {
        return "qmi".into();
    }
    String::new()
}

/// 协议名的中文展示（没认出来就返回原值）。
pub fn dial_kind_label(kind: &str) -> String {
    match kind.trim().to_lowercase().as_str() {
        "qmi" => "QMI",
        "ecm" => "ECM",
        "mbim" => "MBIM",
        "rndis" => "RNDIS",
        "ncm" => "NCM",
        other => other,
    }
    .to_string()
}

/// 取某个取值的拨号方式（表外取值返回 None）。
pub fn dial_type_by_value(value: &str) -> Option<DialType> {
    let v = value.trim();
    dial_types().into_iter().find(|t| t.value == v)
}

/// 按归一化协议名取拨号方式（跨厂商时用这条；空 / unknown 返回 None）。
pub fn dial_type_by_kind(kind: &str) -> Option<DialType> {
    let k = kind.trim().to_lowercase();
    if k.is_empty() || k == "unknown" {
        return None;
    }
    dial_types().into_iter().find(|t| t.kind == k)
}

/// 这台模组的数据呼叫是不是归主机侧拨号器（QMI/MBIM 归主机侧拨号器，其余走模组侧 AT 激活）。
///
/// ⚠️ 只看类型，不看 `[net] host_dial`：host_dial 关掉时是「不许拨号器跑」，
/// 由 hostDialStopReason 负责拦住。
pub fn wan_host_dial_by_daemon(kind: &str) -> bool {
    matches!(kind.trim().to_lowercase().as_str(), "qmi" | "mbim")
}

// ---------- USB 描述符 ----------

/// 模组 USB 侧的实际描述（AT 取值拿不到时的兜底依据）。
///
/// 只看两样：VID/PID 与**各接口的类码**。类码是 USB-IF 的通用约定
/// （02/06 = CDC-ECM 控制口、02/0d = CDC-NCM 控制口、02/0e = MBIM、ef/04/01 = RNDIS；
/// 0a 只是 ECM/NCM/MBIM 共用的数据口），与厂商无关。
#[derive(Debug, Clone, Serialize, Default)]
pub struct UsbDesc {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub vid: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub pid: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub product: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub classes: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// 拆一个「类码」字符串 → 类/子类/协议（都归一成两位小写十六进制）。
///
/// 容忍三种写法（三种来源各写各的）：
///   · `02/06/00`                            通用（sysfs 拼接、页面展示）
///   · `02-06-00`                            连字符
///   · `USB\Class_02&SubClass_06&Prot_00`    Windows 注册表 CompatibleIDs 原文
///
/// 只有类也能用（子类/协议留空），因为有些固件不填后两位。
pub fn split_usb_class_code(s: &str) -> (String, String, String, bool) {
    let s = s.trim();
    if s.is_empty() {
        return (String::new(), String::new(), String::new(), false);
    }
    // Windows CompatibleIDs 的写法：Class_xx&SubClass_yy&Prot_zz
    let upper = s.to_uppercase();
    if let Some(i) = upper.find("CLASS_") {
        let rest = &s[i + "CLASS_".len()..];
        let rest = rest
            .to_lowercase()
            .replace("subclass_", "")
            .replace("prot_", "");
        let fields: Vec<&str> = rest
            .split(['&', '/', '-'])
            .filter(|f| !f.is_empty())
            .collect();
        return normalize_hex_fields(&fields);
    }
    let fields: Vec<&str> = s
        .split(['/', '-', ',', ' ', ':'])
        .filter(|f| !f.is_empty())
        .collect();
    normalize_hex_fields(&fields)
}

/// 类码字段归一：两位小写十六进制（不够两位补前导零，不是 hex 原样保留）。
fn normalize_hex_fields(fields: &[&str]) -> (String, String, String, bool) {
    let norm = |f: &str| -> Option<String> {
        let f = f.trim();
        if f.len() > 2 || !f.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(format!("{:0>2}", f.to_lowercase()))
    };
    let class = fields.first().and_then(|f| norm(f));
    let Some(class) = class else {
        return (String::new(), String::new(), String::new(), false);
    };
    let sub = fields.get(1).and_then(|f| norm(f)).unwrap_or_default();
    let proto = fields.get(2).and_then(|f| norm(f)).unwrap_or_default();
    (class, sub, proto, true)
}

/// 接口类码 → usbnet 取值（越具体越优先）。
///
/// 第一轮：控制口子类 / RNDIS（02/0e→MBIM、02/0d→NCM、ef/04→RNDIS）；
/// 第二轮：CDC-ECM（02/06，必须在 0a 兜底之前）；
/// 第三轮：只剩 CDC 数据口（0a）→ 认不出 ECM / NCM / MBIM，按 NCM 处理。
pub fn classify_usb_classes(classes: &[String]) -> Option<&'static str> {
    for c in classes {
        let (class, sub, _, ok) = split_usb_class_code(c);
        if !ok {
            continue;
        }
        match (class.as_str(), sub.as_str()) {
            ("02", "0e") => return Some("2"),
            ("02", "0d") => return Some("5"),
            ("ef", "04") => return Some("3"),
            _ => {}
        }
    }
    for c in classes {
        let (class, sub, _, ok) = split_usb_class_code(c);
        if ok && class == "02" && sub == "06" {
            return Some("1");
        }
    }
    // ⚠️ 不再用「单独出现 0a（CDC Data）⇒ NCM」：
    // CDC Data 接口在 ECM / NCM / MBIM 里都会出现，单独一条定不了类型。
    // 实测 FM350-GL 的接口是 `02/02/ff`（ACM）、`0a/00/00`（Data）、`ff/42/01`（私有 RNDIS）
    // —— 按老规则会被判成 NCM，而它实际是 RNDIS（主机侧驱动 rndis_host）。
    // 数据面类型交给「主机侧驱动 > 描述符标准类码 > 机型兜底」这条链（见 `usb_type`）。
    None
}

/// 有没有厂商自定义接口（类码 ff）—— 只有它时按 QMI/NDIS 推断。
pub fn has_vendor_interface(classes: &[String]) -> bool {
    classes.iter().any(|c| {
        let (class, _, _, ok) = split_usb_class_code(c);
        ok && class == "ff"
    })
}

/// 把接口类码翻成人话（页面「USB 描述」一栏）。认不出的原样回传，不做猜测。
///
/// ⚠️ CDC 设备里「协议」写在**控制接口（class 02）的子类**上，数据接口（class 0a）是共用的：
/// 02/0d = NCM 控制口、02/06 = ECM 控制口、02/0e = MBIM 控制口、
/// 0a = 数据口（ECM / NCM / MBIM 都长这样，光看它认不出协议）。
pub fn class_summary(code: &str) -> String {
    let (class, sub, _, ok) = split_usb_class_code(code);
    if !ok {
        return code.to_string();
    }
    let sub_text = if sub.is_empty() { "-" } else { sub.as_str() };
    let label = match (class.as_str(), sub.as_str()) {
        ("02", "0d") => "CDC-NCM 控制接口",
        ("02", "0e") => "CDC-MBIM 控制接口",
        ("02", "06") => "CDC-ECM 控制接口",
        ("02", "02") => "CDC-ACM 串口（AT 口）",
        ("02", _) => return format!("{code} CDC 控制接口（子类 {sub_text}）"),
        ("0a", _) => "CDC 数据接口（ECM / NCM / MBIM 共用）",
        ("ef", "04") => "RNDIS",
        ("ff", "06") => "厂商自定义串口（AT / 诊断口）",
        ("ff", _) => "厂商自定义（AT / QMI / 诊断口）",
        ("08", _) => "大容量存储（U 盘）",
        ("0e", _) => "视频",
        ("01", _) => "音频",
        ("03", _) => "HID",
        ("e0", _) => "无线控制器（蓝牙等）",
        ("00", _) => "未指定（在接口级别定义）",
        _ => return code.to_string(),
    };
    format!("{code} {label}")
}

/// 一串类码 → 一串人话（去重，保持原顺序）。
pub fn class_summary_list(classes: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in classes {
        let s = class_summary(c);
        if s.is_empty() || out.contains(&s) {
            continue;
        }
        out.push(s);
    }
    out
}

// ---------- USB 类型识别结果 ----------

/// 主机侧网卡探测结果（读 sysfs 才有值；见 [`host_iface_hint`]）。
#[derive(Debug, Clone, Serialize, Default)]
pub struct HostIfaceHint {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub iface: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub driver: String,
    /// 据驱动推断出的 usbnet 取值（认不出为空串 = 不猜）
    #[serde(skip_serializing_if = "String::is_empty")]
    pub value: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub vid: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub pid: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub product: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub classes: Vec<String>,
}

/// USB 类型识别的完整结果（`GET /api/dial` 的 `usb` 字段）。
///
/// 三条识别路：
///   ① 问固件 `AT+QCFG="usbnet"`（source=at，最权威）；
///   ② 读 USB 描述符的接口类码（source=descriptor）；
///   ③ 读主机侧网卡的驱动（source=hostiface）。
/// 协议的判定顺序：**AT 取值表里的名字** → usbnet 取值表 → 主机侧驱动名。
#[derive(Debug, Clone, Serialize, Default)]
pub struct DialTypeInfo {
    pub modem_id: u32,
    /// usbnet 取值（认不出为空串）
    pub value: String,
    /// 取值表里的展示名（如 "QMI/NDIS"）
    pub name: String,
    /// 归一化协议名：qmi / ecm / mbim / rndis / ncm / unknown
    pub kind: String,
    /// 识别依据：at / descriptor / hostiface / none
    pub source: String,
    pub confident: bool,
    /// 本机实际用的查询指令（目前只有移远系 `AT+QCFG="usbnet"` 一条路）
    #[serde(skip_serializing_if = "String::is_empty")]
    pub query_cmd: String,
    /// 该类型的拨号方式（取值/协议查表；认不出为 None）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dial: Option<DialType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descriptor: Option<UsbDesc>,
    /// 主机侧网卡探测结果（页面字段名沿用上游 `host_iface_hint`）
    #[serde(rename = "host_iface_hint", skip_serializing_if = "Option::is_none")]
    pub host_iface: Option<HostIfaceHint>,
    /// 总线：usb（PCIe 识别属后续阶段，暂不产出）
    pub bus: String,
    /// 命中模块支持清单时给出本型号（型号不在清单里就留空，不猜）
    #[serde(skip_serializing_if = "String::is_empty")]
    pub catalog_model: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub catalog_usb: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub catalog_pcie: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
    pub probed_at: String,
}

/// usbnet 取值 → 展示名（跨厂商通用表）。
///
/// ⚠️ 与 [`super::usbnet`] 页面那张表的 `RMNET` 口径不同：这里要拿名字反推协议
/// （`dial_kind_from_name`），"QMI/NDIS" 才能认出 qmi，"RMNET" 认不出。
pub fn usbnet_mode_name(value: &str) -> &'static str {
    match value.trim() {
        "0" => "QMI/NDIS",
        "1" => "ECM",
        "2" => "MBIM",
        "3" => "RNDIS",
        "5" => "NCM",
        _ => "",
    }
}

// ---------- 主机侧网卡（sysfs，不发 AT） ----------

/// 一张主机网卡的快照。
#[derive(Debug, Clone, Default)]
pub struct IfaceInfo {
    pub name: String,
    pub up: bool,
    /// 强候选（名字里直接指向 USB / WWAN）
    pub strong: bool,
    pub addr: Vec<String>,
}

/// 拒绝名单：名字里出现这些词的一定不是模组数据口。
const DIAL_IFACE_REJECT: &[&str] = &[
    "loopback",
    "docker",
    "veth",
    "vethernet",
    "wsl",
    "bluetooth",
    "蓝牙",
    "wi-fi",
    "wifi",
    "wlan",
    "wireless",
    "无线",
    // OpenWrt 的无线接口不一定叫 wlan*（新命名是 phy0-ap0 / phy1-mesh0 这种）
    "phy",
    "-ap",
    "mesh",
    "virtualbox",
    "vmware",
    "vmnet",
    "hyper-v",
    "tap",
    "tun",
    "tailscale",
    "zerotier",
    "openvpn",
    "wireguard",
    "hamachi",
    "npcap",
    "radmin",
    "default switch",
    "bridge",
    "br-",
    "virbr",
    "npf",
    "vpn",
];

/// 强候选：名字里直接指向 USB / WWAN（可信度高）。
const DIAL_IFACE_STRONG: &[&str] = &[
    "wwan", "rmnet", "wwx", "usb", "enx", "rndis", "cdc-wdm", "qmi",
];

/// 弱候选：通用以太网名（只作参考）。
const DIAL_IFACE_WEAK: &[&str] = &["eth", "en", "以太网", "ethernet"];

/// 这张网卡像不像模组的数据口。第二个返回值表示「可信」（强候选）。
pub fn match_dial_iface(name: &str) -> (bool, bool) {
    let n = name.trim().to_lowercase();
    if n.is_empty() {
        return (false, false);
    }
    for bad in DIAL_IFACE_REJECT {
        if n.contains(bad) {
            return (false, false);
        }
    }
    for p in DIAL_IFACE_STRONG {
        if n.contains(p) {
            return (true, true);
        }
    }
    for p in DIAL_IFACE_WEAK {
        if n.contains(p) {
            return (true, false);
        }
    }
    (false, false)
}

/// 读某块网卡的 IPv4 地址（带 5 秒缓存）。
///
/// ## 为什么用外部 `ip` 而不是 sysfs
///
/// `/sys/class/net/<if>/` 里**没有 IP 地址**（只有 MAC/统计/operstate）；
/// IPv6 能从 `/proc/net/if_inet6` 读到，IPv4 则必须走 `getifaddrs` ——
/// Rust 标准库没有这个接口，而本仓库刻意不引 libc 依赖（OpenWrt 交叉编译越省越好）。
///
/// 于是用 `ip -o addr show dev <dev>` 一次取**双族**地址：OpenWrt 自带
/// iproute2，输出稳定，一行一台地址。IPv6 链路本地（`fe80::/10`，`scope link`）
/// 不是可路由地址，读出来会把「IPv6-only 已就绪」误判成在线、也会让页面把
/// 一个 fe80 地址当成本机 IPv6 —— 一律过滤（C-08）。
///
/// **带 5 秒缓存**是因为 `/api/dial` 与 `/api/snapshot` 都会被页面轮询，
/// 不缓存就会每 3 秒 fork 一个进程 —— 在 MT7621 这类小机器上很浪费。
///
/// `pub(crate)`：拨号协调器的掉线自愈（`runtime::dialer`）也用它判
/// 「会话在跑但数据网卡一直没有地址」（对齐上游 `hostDialHasAddr`）。
pub(crate) fn iface_addrs_cached(dev: &str) -> Vec<String> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Option<(String, Instant, Vec<String>)>> = Mutex::new(None);

    if dev.trim().is_empty() {
        return Vec::new();
    }
    {
        let g = CACHE.lock().unwrap();
        if let Some((d, at, addrs)) = g.as_ref() {
            if d == dev && at.elapsed() < Duration::from_secs(5) {
                return addrs.clone();
            }
        }
    }
    let addrs = read_iface_addrs(dev);
    *CACHE.lock().unwrap() = Some((dev.to_string(), Instant::now(), addrs.clone()));
    addrs
}

/// 解析 `ip -o addr show dev <dev>` 的输出（纯函数，便于单测）。
///
/// 行形如：
///   `2: eth2    inet 10.42.0.16/24 brd 10.42.0.255 scope global eth2`
///   `2: eth2    inet6 2408:.../64 scope global dynamic`
///   `2: eth2    inet6 fe80::.../64 scope link`    ← 丢弃
fn parse_iface_addrs(text: &str) -> Vec<String> {
    let mut v = Vec::new();
    for line in text.lines() {
        let (v6, rest) = if let Some(p) = line.find(" inet ") {
            (false, &line[p + 6..])
        } else if let Some(p) = line.find(" inet6 ") {
            (true, &line[p + 7..])
        } else {
            continue;
        };
        let addr = rest.split_whitespace().next().unwrap_or("");
        if addr.is_empty() {
            continue;
        }
        if v6 {
            // fe80::/10 链路本地：scope link 或前缀落在 fe80–febf。二者取一即丢弃。
            let low = addr.to_ascii_lowercase();
            let link_local = low.starts_with("fe8")
                || low.starts_with("fe9")
                || low.starts_with("fea")
                || low.starts_with("feb");
            if link_local || rest.contains("scope link") {
                continue;
            }
        }
        v.push(addr.to_string());
    }
    v
}

/// 真正执行 `ip -o addr show dev <dev>`（双族）。
fn read_iface_addrs(dev: &str) -> Vec<String> {
    let out = std::process::Command::new("ip")
        .args(["-o", "addr", "show", "dev", dev])
        .output();
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_iface_addrs(&String::from_utf8_lossy(&out.stdout))
}

/// netifd 接口在线时长（秒）—— `ifstatus <iface>` 的 `uptime`，带 5 秒缓存。
///
/// 这才是页面「连接时间」该跟随的「接口时间」，见 `dial_status()` 第 ⑤ 步：
/// 模组会话 `connected_at` 会因重拨/接口重建与接口真实在线时间对不上，内存
/// 观测起点又会因 modemd 重启归零；netifd 的 uptime 跨重启保持正确。
/// 与 `iface_addrs_cached` 同款缓存理由：`/api/dial`、`/api/snapshot` 被轮询，
/// 不缓存就会每次 fork 一个 `ifstatus`。
fn netifd_iface_uptime_cached(iface: &str) -> Option<u64> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Option<(String, Instant, Option<u64>)>> = Mutex::new(None);

    let iface = iface.trim();
    if iface.is_empty() {
        return None;
    }
    {
        let g = CACHE.lock().unwrap();
        if let Some((n, at, up)) = g.as_ref() {
            if n == iface && at.elapsed() < Duration::from_secs(5) {
                return *up;
            }
        }
    }
    let up = read_iface_uptime(iface);
    *CACHE.lock().unwrap() = Some((iface.to_string(), Instant::now(), up));
    up
}

/// 真正执行 `ifstatus <iface>` 并解析 JSON 里的 `uptime`（秒）。
fn read_iface_uptime(iface: &str) -> Option<u64> {
    let out = std::process::Command::new("ifstatus")
        .arg(iface)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_iface_uptime(&String::from_utf8_lossy(&out.stdout))
}

/// 从 `ifstatus` 的 JSON 输出里取 `uptime`（秒）。0 / 缺失 / 非数字 ⇒ None。
///
/// 单独成函数是为了能单测（`ifstatus` 是外部命令，测试里跑不了）。
fn parse_iface_uptime(json: &str) -> Option<u64> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let up = match v.get("uptime") {
        Some(serde_json::Value::Number(n)) => n.as_u64(),
        Some(serde_json::Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    };
    up.filter(|&u| u > 0)
}

/// 扫一遍主机网卡，挑出可能是模组数据口的那些（强候选在前，其余按名字排）。
///
/// 只是**提示**：真正把网卡拉起来要看主机侧的驱动/拨号器（见 [`DialType::host_setup`]），
/// 本程序不去改主机的路由/接口（那属于路由器固件该干的事）。
///
/// ⚠️ 已知差距（如实记录）：枚举接口能同时拿到**地址**，
/// Rust 标准库没有等价的枚举接口，`addr` 暂为空（主机侧 IP 由拨号器/DHCP 配置，
/// 见页面「拨号上网」卡片）。`up` 用 sysfs 的 `operstate != "down"` 近似
/// （IFF_UP 的管理态在 sysfs 里没有单独文件）。
pub fn dial_iface_snapshot() -> Vec<IfaceInfo> {
    let mut out: Vec<IfaceInfo> = Vec::new();
    let entries = match std::fs::read_dir("/sys/class/net") {
        Ok(e) => e,
        Err(_) => return out,
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let (ok, strong) = match_dial_iface(&name);
        if !ok {
            continue;
        }
        let up = std::fs::read_to_string(e.path().join("operstate"))
            .map(|s| s.trim() != "down")
            .unwrap_or(false);
        // addr 现在是真的（带缓存）：早先留空，导致「链路有没有地址」判不出来，
        // 拨号状态只能退化成「接口 UP 就算连着」——那正是用户报的「读不到状态」。
        let addr = iface_addrs_cached(&name);
        out.push(IfaceInfo {
            name,
            up,
            strong,
            addr,
        });
    }
    out.sort_by(|a, b| match (a.strong, b.strong) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a.name.cmp(&b.name),
    });
    out
}

/// 从候选里挑一个最像的：优先「已 up」的强候选，其次任意强候选，最后弱候选。
pub fn pick_dial_iface(list: &[IfaceInfo]) -> Option<IfaceInfo> {
    let rank = |i: &IfaceInfo| -> u8 {
        match (i.strong, i.up, i.addr.is_empty()) {
            (true, true, _) => 0,
            (true, _, _) => 1,
            (false, true, false) => 2,
            _ => 3,
        }
    };
    let mut best: Option<&IfaceInfo> = None;
    for i in list {
        if best.map(|b| rank(i) < rank(b)).unwrap_or(true) {
            best = Some(i);
        }
    }
    best.cloned()
}

/// 读模组 USB 侧的实际描述（VID/PID + 各接口类码）。
///
/// 拿不到（不是 USB 串口 / 没有 sysfs）时返回 None，调用方退化成「类型未知」而不是报错。
pub fn usb_descriptor_for_port(port: &str) -> Option<UsbDesc> {
    let dev = sysfs::tty_usb_device_dir(port)?;
    let mut d = UsbDesc {
        source: "sysfs".into(),
        ..UsbDesc::default()
    };
    d.vid = sysfs::read_hex_id(&dev.join("idVendor"));
    d.pid = sysfs::read_hex_id(&dev.join("idProduct"));
    d.product = sysfs::read_line(&dev.join("product"));
    // 各接口（1-1:1.0 / 1-1:1.1 …）的类码
    if let Ok(entries) = std::fs::read_dir(&dev) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !e.path().is_dir() || !sysfs::is_interface_dir_name(&name) {
                continue;
            }
            if let Some(code) = sysfs::interface_code(&e.path()) {
                d.classes.push(code);
            }
        }
    }
    if d.classes.is_empty() {
        // 非复合设备（或老内核不在接口目录放类码）→ 退回设备级类码
        if let Some(code) = sysfs::interface_code(&dev) {
            d.classes.push(code);
        }
    }
    d.classes = reduce_usb_codes(&d.classes);
    if d.vid.is_empty() && d.classes.is_empty() {
        return None;
    }
    Some(d)
}

/// 这个 AT 口对应的 USB 设备**持有的网卡名**（`<usb dir>/net/*`，排序后）。
///
/// 组网要按模组逐个绑 `device`，而「主机侧网卡候选」是**全局扫描**、分不清哪个
/// 口属于哪个模组 —— 多模组时会把两张卡都绑到 `modem1` 上。sysfs 的 `net/`
/// 子目录按 USB 设备组织，从这里取才是准的。
///
/// QMAP 模组会返回两张（`wwan0` 父口 + `wwan0_1` mux 数据口）：两个都交出去，
/// 由调用方按 `qmap_mode` 挑数据口（见 `netprov/provision.rs`）。
pub fn usb_netifs_for_port(port: &str) -> Vec<String> {
    let Some(dev) = sysfs::tty_usb_device_dir(port) else {
        return Vec::new();
    };
    let mut out = Vec::new();

    // ① USB **device** 层：/sys/bus/usb/devices/2-1/net/
    //
    //    少数固件把网卡挂在这一层，保留是为了兼容。
    collect_net_names(&dev, &mut out);

    // ② USB **interface** 层：/sys/bus/usb/devices/2-1/2-1:1.0/net/
    //
    //    ⚠️ **这才是常见位置**，早先漏了这一层，导致 RNDIS 模组永远
    //    推不出数据网卡 —— 实机 FM350-GL：AT 口在 `2-1:1.6`，而
    //    `eth2` 的 `net/` 挂在 `2-1:1.0`（另一个 interface）。只查 device 层
    //    拿到空列表，`host_iface` 就为空，拨号页显示「状态未知」而实际
    //    链路早就通了（eth2 有地址、默认路由也在走它）。
    //
    //    QMI 的 `wwan0` 同理（在 QMI interface 下）。
    if let Ok(entries) = std::fs::read_dir(&dev) {
        for e in entries.flatten() {
            let sub = e.path();
            if sub.is_dir() {
                collect_net_names(&sub, &mut out);
            }
        }
    }

    out.sort();
    out.dedup();
    out
}

/// 把 `dir/net/*` 里的网卡名收进 `out`（目录不存在就是空操作）。
///
/// ## 必须下钻 QMAP mux 一层
///
/// QMI/QMAP 驱动的 sysfs 拓扑是 **嵌套** 的：
///
/// ```text
/// <usb 接口>/net/wwan0            ← 父口，qmap_mode=1，但**没有 IP**
/// <usb 接口>/net/wwan0/net/wwan0_1  ← 真正的 mux 数据口（QModem 的
///                                      modem_netdev.sh 也是按这个层级识别的）
/// ```
///
/// 旧实现只列 `net/` 的直接子项，于是候选里只有父口：UCI `device`、
/// 拨号器 `-i`、地址/统计全落到父口，而 QMI 会话绑的是 mux `0x81` ——
/// netifd 永远 NO-CARRIER，每 120s 拆建会话死循环。
fn collect_net_names(dir: &std::path::Path, out: &mut Vec<String>) {
    let net = dir.join("net");
    let Ok(entries) = std::fs::read_dir(&net) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.is_empty() {
            continue;
        }
        out.push(name.clone());
        // QMAP mux：<dir>/net/<父口>/net/<mux>
        if let Ok(children) = std::fs::read_dir(net.join(&name).join("net")) {
            for child in children.flatten() {
                let mux = child.file_name().to_string_lossy().to_string();
                if !mux.is_empty() {
                    out.push(mux);
                }
            }
        }
    }
}

/// 去重 + 收敛成最具体的那条类码（同一类里，别人比它具体 → 它是简写，去掉）。
pub fn reduce_usb_codes(codes: &[String]) -> Vec<String> {
    let mut triples: Vec<(String, String, String)> = Vec::new();
    for c in codes {
        let (class, sub, proto, ok) = split_usb_class_code(c);
        if ok {
            triples.push((class, sub, proto));
        }
    }
    let mut out: Vec<String> = Vec::new();
    for (i, t) in triples.iter().enumerate() {
        let mut shorthand = false;
        for (j, u) in triples.iter().enumerate() {
            if i == j || u.0 != t.0 {
                continue;
            }
            if t.1.is_empty() && !u.1.is_empty() {
                shorthand = true;
                break;
            }
            if t.2.is_empty() && !u.2.is_empty() && u.1 == t.1 {
                shorthand = true;
                break;
            }
        }
        if shorthand {
            continue;
        }
        let mut code = t.0.clone();
        if !t.1.is_empty() {
            code.push('/');
            code.push_str(&t.1);
        }
        if !t.2.is_empty() {
            code.push('/');
            code.push_str(&t.2);
        }
        if !out.contains(&code) {
            out.push(code);
        }
    }
    out.sort();
    out
}

/// 主机侧网卡**驱动名** → usbnet 取值（认不出返回空串 = 不猜）。
///
/// 驱动名是内核给的、与厂商无关，所以可以据此断定协议：
/// QMI 只有 qmi_wwan（或老 GobiNet）在管，MBIM 只有 cdc_mbim，ECM 只有 cdc_ether。
pub fn usbnet_from_host_driver(driver: &str) -> String {
    let d = driver.trim().to_lowercase();
    if d.is_empty() {
        return String::new();
    }
    let exact = match d.as_str() {
        "qmi_wwan" | "gobinet" | "gobi" => "0",
        "cdc_mbim" => "2",
        "cdc_ether" | "cdc_subset" => "1",
        "rndis_host" => "3",
        "cdc_ncm" | "huawei_cdc_ncm" => "5",
        _ => "",
    };
    if !exact.is_empty() {
        return exact.to_string();
    }
    // 有些内核/定制固件给驱动名加后缀（如 qmi_wwan_q / cdc_mbim_qcom）
    if d.starts_with("qmi_wwan") || d.starts_with("gobinet") {
        return "0".into();
    }
    if d.starts_with("cdc_mbim") {
        return "2".into();
    }
    if d.starts_with("cdc_ncm") || d.ends_with("_cdc_ncm") {
        return "5".into();
    }
    if d.starts_with("cdc_ether") || d.starts_with("cdc_subset") {
        return "1".into();
    }
    if d.starts_with("rndis") {
        return "3".into();
    }
    String::new()
}

/// 从网卡 uevent 里取 DRIVER=xxx（读不到返回空串）。
fn net_uevent_driver(path: &std::path::Path) -> String {
    let Ok(s) = std::fs::read_to_string(path) else {
        return String::new();
    };
    for line in s.lines() {
        if let Some(v) = line.trim().strip_prefix("DRIVER=") {
            return v.trim().to_string();
        }
    }
    String::new()
}

/// 读单张网卡的驱动名 + USB 祖先信息（读不到返回 None）。
fn read_host_iface_hint(name: &str) -> Option<HostIfaceHint> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let base = std::path::Path::new("/sys/class/net").join(name);
    if !base.exists() {
        return None;
    }
    let mut h = HostIfaceHint {
        iface: name.to_string(),
        ..HostIfaceHint::default()
    };
    h.driver = net_uevent_driver(&base.join("uevent"));
    if h.driver.is_empty() {
        if let Ok(real) = std::fs::canonicalize(base.join("device").join("driver")) {
            h.driver = real
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
        }
    }
    h.value = usbnet_from_host_driver(&h.driver);
    // USB 祖先目录（网卡绑在 USB 接口上时才有）：VID/PID/产品名 + 各接口类码
    if let Some(dev) = sysfs::ancestor_with(&base.join("device"), "idVendor") {
        h.vid = sysfs::read_hex_id(&dev.join("idVendor"));
        h.pid = sysfs::read_hex_id(&dev.join("idProduct"));
        h.product = sysfs::read_line(&dev.join("product"));
        if let Ok(entries) = std::fs::read_dir(&dev) {
            for e in entries.flatten() {
                let ename = e.file_name().to_string_lossy().to_string();
                if !e.path().is_dir() || !sysfs::is_interface_dir_name(&ename) {
                    continue;
                }
                if let Some(code) = sysfs::interface_code(&e.path()) {
                    h.classes.push(code);
                }
            }
        }
        if h.classes.is_empty() {
            if let Some(code) = sysfs::interface_code(&dev) {
                h.classes.push(code);
            }
        }
        h.classes = reduce_usb_codes(&h.classes);
    }
    if h.driver.is_empty() && h.vid.is_empty() && h.classes.is_empty() {
        return None;
    }
    Some(h)
}

/// 扫本机网卡，挑一张「像模组数据口」的，读它的驱动名与 USB 祖先。
///
/// 优先返回**能据驱动判定协议**的那张（如 wwan0 + qmi_wwan）；
/// 一张都判不出来时，返回有名字信息的那张（至少能把 VID:PID 补上）。
pub fn host_iface_hint() -> Option<HostIfaceHint> {
    let mut fallback: Option<HostIfaceHint> = None;
    for c in dial_iface_snapshot() {
        let Some(h) = read_host_iface_hint(&c.name) else {
            continue;
        };
        if !h.value.is_empty() {
            return Some(h);
        }
        if fallback.is_none() && (!h.driver.is_empty() || !h.vid.is_empty()) {
            fallback = Some(h);
        }
    }
    fallback
}

/// 按**这个模组**的 USB 设备取主机侧网卡驱动提示（多模组时不会串）。
///
/// `usb_netifs_for_port` 只列该 USB 设备 `net/` 下的网卡；QMAP 模组会同时给出
/// 父口与 mux 口，优先挑 mux 数据口（地址在它上面）。
pub fn iface_hint_for_port(port: &str) -> Option<HostIfaceHint> {
    let names = usb_netifs_for_port(port);
    let mut fallback: Option<HostIfaceHint> = None;
    for n in &names {
        let Some(h) = read_host_iface_hint(n) else {
            continue;
        };
        if !h.value.is_empty() {
            return Some(h);
        }
        if fallback.is_none() {
            fallback = Some(h);
        }
    }
    fallback
}

/// 机型特例：广和通 350 系列（FM350 / RW350）主机侧 DHCP 很慢/不稳。
///
/// 判据统一走 [`is_fibocom_350`]，与 `hostnic::quirk` / `is_fibocom_mtk` 同源。
pub fn host_nic_quirk(model: &str) -> Option<&'static str> {
    if super::modem::is_fibocom_350(model) {
        return Some(
            "广和通 350 系列（FM350 / RW350）的 USB 网卡 DHCP 很慢/不稳：实测要么几十秒到一两分钟才回，\
             要么干脆不回 —— 主机侧就长期挂在 169.254.x.x 上、没有默认路由，模组侧拨号成功也上不了网。\
             两条路：等它 DHCP（「先试 DHCP」），或把网卡 IP 手工配成与模组对应（同网段 + 网关指向模组）。",
        );
    }
    None
}

// ---------- 拨号前置体检 ----------

/// 拨号前置体检结果：把「拨号失败」还原成「卡在哪一步之前」。
///
/// 只在**失败路径**调用（成功路径零成本），因为激活 PDP 失败的原因十有八九
/// 不在 PDP 本身，而在更前面的 SIM / 飞行模式 / 注册态。缺了这一步，
/// 界面上只会看到一句「激活失败：+CME ERROR: xxx」，排障时无从下手。
#[derive(Debug, Default, Clone, Serialize)]
pub struct DialReadiness {
    /// `AT+CPIN?` 是否 READY（None = 问不出来）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sim_ready: Option<bool>,
    /// `AT+CFUN?` 的第一个字段（1 = 全功能，4 = 飞行模式）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cfun: Option<i32>,
    /// PS 注册态（`AT+CEREG?` 第 2 字段；1 = 归属已注册，5 = 漫游已注册）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reg_state: Option<i32>,
    /// 三条原始应答，排障时直接贴出来
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub raw: Vec<(String, String)>,
}

impl DialReadiness {
    /// 三项全中就绪。
    pub fn ok(&self) -> bool {
        self.sim_ready == Some(true)
            && self.cfun != Some(4)
            && self.reg_state.is_some_and(|s| s == 1 || s == 5)
    }

    /// 未就绪的中文原因串；全部就绪时返回空串。
    pub fn reason(&self) -> String {
        let mut why = Vec::new();
        match self.sim_ready {
            Some(false) => why.push("SIM 卡未就绪（AT+CPIN? 不是 READY，可能要输 PIN 或卡没插好）"),
            None => why.push("读不到 SIM 卡状态（AT+CPIN? 无应答）"),
            Some(true) => {}
        }
        if self.cfun == Some(4) {
            why.push("模组处于飞行模式（AT+CFUN? = 4），要先退出");
        }
        match self.reg_state {
            Some(s) if s == 1 || s == 5 => {}
            Some(_) => why.push("模组未注册上网络（AT+CEREG? 第 2 字段既不是 1 也不是 5）"),
            None => why.push("读不到注册状态（AT+CEREG? 无应答）"),
        }
        why.join("；")
    }
}

impl Modem {
    /// 做一次拨号前置体检（三条 AT，只在拨号失败时调）。
    ///
    /// 注册态必须问 `AT+CEREG?`：5G 附着时 `AT+CREG?` 可能恒回 `0,0`，
    /// 拿它当判据会把「已注册」误判成「未注册」。某家没有 CEREG 时
    /// 回落 CREG / CGREG（复用注册态解析的分派）。
    ///
    /// ⚠️ 与 QModem `check_dial_prepare()`（`modem_dial.sh:570-624`）的**有意差异**：
    /// 上游在检查通过后无条件补一条 `AT+CFUN=1`（`cmd_dial_cfun_enable`，:619），
    /// 本项目**只读不写** —— 飞行模式在本项目是显式用户动作
    /// （`/api/airplane/set`），拨号器偷偷改射频状态会在用户不知情时
    /// 重置协议栈；体检结果会把「在飞行模式」写进失败原因，由用户自己决定
    /// 要不要退。同时上游还查「USB 网卡在不在」，本项目放到拨号后的
    /// 网卡就绪阶段（phase iface）判，更接近「拨号失败的真实原因」。
    pub fn dial_readiness(&self) -> DialReadiness {
        let mut rd = DialReadiness::default();

        let pin = self.at_cmd_prio(Prio::Data, "AT+CPIN?");
        rd.sim_ready = Some(pin.lines().any(|l| l.to_uppercase().contains("READY")));
        rd.raw
            .push(("AT+CPIN?".to_string(), pin.trim().to_string()));

        let cfun = self.at_cmd_prio(Prio::Data, "AT+CFUN?");
        // 形如 `+CFUN: 1`；飞行模式是 4
        rd.cfun = cfun
            .lines()
            .find(|l| l.contains("CFUN"))
            .and_then(|l| l.split(':').nth(1))
            .map(|v| v.trim().split(',').next().unwrap_or("").trim())
            .and_then(|v| v.parse::<i32>().ok());
        rd.raw
            .push(("AT+CFUN?".to_string(), cfun.trim().to_string()));

        // CEREG 优先；回显里没有就换 CREG / CGREG 再试
        let mut reg: Option<i32> = None;
        let mut used = String::new();
        let mut resp = self.at_cmd_prio(Prio::Data, "AT+CEREG?");
        if resp.contains("+CEREG") {
            used = "AT+CEREG?".to_string();
            reg = Some(regstate::parse(&resp, "+CEREG").stat);
        } else {
            for (cmd, tag) in [("AT+CGREG?", "+CGREG"), ("AT+CREG?", "+CREG")] {
                let r = self.at_cmd_prio(Prio::Data, cmd);
                if r.contains(tag.trim_start_matches('+')) {
                    used = cmd.to_string();
                    resp = r;
                    reg = Some(regstate::parse(&resp, tag).stat);
                    break;
                }
            }
        }
        rd.reg_state = reg;
        rd.raw.push((used, resp.trim().to_string()));

        rd
    }
}

// ---------- AT+CGPADDR 解析（三种固件写法） ----------

/// 粗校验：可用的点分十进制 IPv4（恰好 4 段、0~255、不是全零）。
pub fn looks_like_ip(s: &str) -> bool {
    let s = s.trim();
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 4 {
        return false;
    }
    let mut all_zero = true;
    for p in parts {
        match p.parse::<u32>() {
            Ok(n) if n <= 255 => {
                if n != 0 {
                    all_zero = false;
                }
            }
            _ => return false,
        }
    }
    !all_zero
}

/// 拆一个地址字段 → (ipv4, ipv6)。三种固件写法都认：
///
///   · 标准：`"10.42.1.67","2001:db8:1:2::8"`（两引号字段）
///   · 双栈挤在一个字段里，空格分隔
///   · 16 段点分十进制 = IPv6（广和通 / 移远部分固件的怪写法）
///
/// 两个家族都走 [`super::addr`] 的归一化，与 `AT+CGCONTRDP` 那条路
/// （`network::split_addr`）同一套判据；只报接口标识（前 8 字节全 0）
/// 的地址按项目惯例**不显示**，实测见 `addr` 的模块文档。
pub fn split_addrs(field: &str) -> (String, String) {
    let mut ipv4 = String::new();
    let mut ipv6 = String::new();
    for part in field.split(',') {
        let part = part.trim().trim_matches('"').trim();
        if part.is_empty() {
            continue;
        }
        // 标准写法（含冒号）走统一归一化：结构不合格（`gg::1`、两个 `::`、
        // 组数不对、组过长）与占位地址（`::` / `::1`）都在这里被拦下。
        // 比 16 字节十进制那种怪写法更常见，所以先判它。
        if part.contains(':') {
            if ipv6.is_empty() {
                if let Some(v6) = addr::normalize_ipv6(part) {
                    ipv6 = v6;
                }
            }
            continue;
        }
        let segs: Vec<&str> = part.split('.').collect();
        if segs.len() == 4 && looks_like_ip(part) && ipv4.is_empty() {
            ipv4 = part.to_string();
            continue;
        }
        // 16 段点分十进制 = IPv6（广和通 / 移远部分固件的怪写法）。
        // 解码与「不可信地址」判据都在 addr 里，与 AT+CGCONTRDP 那条路
        // （network::split_addr）共用同一套 —— 同一份固件输出不能因为
        // 来自不同指令就解出两个样。
        if segs.len() == 16 && ipv6.is_empty() {
            if let Some(v6) = addr::normalize_ipv6(part) {
                ipv6 = v6;
            }
        }
    }
    (ipv4, ipv6)
}

/// `AT^SETAUTODIAL?` 应答是否表示「自拨已开启」。
///
/// 应答形如 `^SETAUTODIAL: 1,4`；固件也可能印成 `^SETAUTODAIL:`（手册自身
/// 拼写不一致，见上游 luci-app-mt5700）。取关键字后第一个逗号段作为开关，
/// 容忍冒号/逗号后的空格 —— 早先按子串 `":1"` 判断，遇到 `": 1"` 会误判成
/// 「没开」，一次点击断开就退化成不碰射频、挂不断数据。
fn autodial_is_on(resp: &str) -> bool {
    resp.lines().any(|line| {
        let l = line.trim();
        if !l.to_ascii_uppercase().contains("SETAUTO") {
            return false;
        }
        l.split(':')
            .nth(1)
            .and_then(|rest| rest.split(',').next())
            .map(|v| v.trim() == "1")
            .unwrap_or(false)
    })
}

/// `AT^NDISSTATQRY?` 应答 → USB 数据面是否已连接。
///
/// 手册 §16.4.1/§16.4.5：`^NDISSTATQRY: <cid>,<stat>[,...]`，**首段是 cid**，
/// 只有 `cid == 1 && stat == 1` 才算已连接（上游曾把首段当状态读，已修正）。
/// 无该行 / 字段不足 / 非数字 → `None`（无法判定，不是「未连接」）。
fn ndis_stat_active(resp: &str) -> Option<bool> {
    let line = resp
        .lines()
        .find(|l| l.trim().to_ascii_uppercase().starts_with("^NDISSTATQRY"))?;
    let mut f = line.split(':').nth(1)?.split(',');
    let cid: i32 = f.next()?.trim().parse().ok()?;
    let stat: i32 = f.next()?.trim().parse().ok()?;
    Some(cid == 1 && stat == 1)
}

/// 从 `AT+CGPADDR` 应答里取主数据上下文的 IPv4/IPv6。
///
/// 优先 preferCID（通常 cid=1），拿不到再取第一个非空的上下文。
pub fn parse_cgpaddr(resp: &str, prefer_cid: i32) -> (String, String) {
    let mut first: (String, String) = (String::new(), String::new());
    for line in resp.lines() {
        let Some(field) = extract_field(line, "+CGPADDR") else {
            continue;
        };
        let f = csv(&field);
        let Some(cid) = f.first().and_then(|s| s.trim().parse::<i32>().ok()) else {
            continue;
        };
        // ⚠️ 地址是第一个逗号之后的**全部**字段：可能有两个
        // 引号字段（IPv4 + IPv6），csv 已把引号去掉，这里用逗号拼回去交给 split_addrs。
        let addrs = f[1..].join(",");
        let (v4, v6) = split_addrs(&addrs);
        if v4.is_empty() && v6.is_empty() {
            continue;
        }
        if cid == prefer_cid {
            return (v4, v6);
        }
        if first.0.is_empty() && first.1.is_empty() {
            first = (v4, v6);
        }
    }
    first
}

// ---------- IMS 上下文 ----------

/// APN 名字看起来是 IMS：`ims` / `IMS` / `ims.apn` / `ims-xxx`。
///
/// 以 ims 开头，且紧接着不是字母数字（`imsfoo` 不算，防止误伤普通 APN）。
pub fn ims_apn_name(apn: &str) -> bool {
    let s = apn.trim().to_lowercase();
    let Some(rest) = s.strip_prefix("ims") else {
        return false;
    };
    match rest.chars().next() {
        None => true,
        Some(c) => !(c.is_ascii_lowercase() || c.is_ascii_digit()),
    }
}

/// 从上下文列表里挑出「IMS 上下文」的 cid（去重、升序）。
///
/// 判据：
///   1. APN 就是 ims 的各种写法；
///   2. 内部上下文（被标成 IMS/sos）且 **cid == 1**、APN 为空 —— 有些固件 IMS 那条
///      不写 APN；3GPP 的惯例是 cid 1 留给 IMS。别的空 APN 上下文只是「没配置」。
pub fn ims_context_cids(ctxs: &[Context]) -> Vec<i32> {
    let mut out: Vec<i32> = Vec::new();
    for c in ctxs {
        let hit = ims_apn_name(&c.apn) || (c.cid == 1 && c.apn.trim().is_empty() && c.internal);
        if !hit || out.contains(&c.cid) {
            continue;
        }
        out.push(c.cid);
    }
    out.sort_unstable();
    out
}

/// 一次「顺带激活 IMS」的结果（给步骤/日志用）。
#[derive(Debug, Clone)]
pub struct ImsActivateResult {
    /// ok（激活成功或本来就在激活状态）/ skip（没有 IMS 上下文）/ fail
    pub status: String,
    pub note: String,
}

impl Modem {
    /// 把 IMS 上下文激活起来（拨号后调用）。
    ///
    /// `ctxs` 传调用方**刚读到**的上下文列表（省一条 `AT+CGDCONT?`）。
    /// 已经是激活状态的不再发指令；失败只记日志，**绝不返回 error 打断上层**
    /// （实测 FM350 拒绝手动激活 IMS：`AT+CGACT=1,1` 直接 ERROR）。
    pub fn activate_ims(&self, ctxs: &[Context]) -> ImsActivateResult {
        let cids = ims_context_cids(ctxs);
        if cids.is_empty() {
            return ImsActivateResult {
                status: "skip".into(),
                note: "模组没上报 IMS 上下文（跳过）".into(),
            };
        }
        let mut done: Vec<String> = Vec::new();
        let mut failed: Vec<String> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        for cid in cids {
            if let Some(c) = ctxs.iter().find(|c| c.cid == cid) {
                if c.active {
                    skipped.push(cid.to_string());
                    continue;
                }
            }
            match self.set_pdp(cid, true, false) {
                Ok(_) => done.push(cid.to_string()),
                Err(e) => failed.push(format!("cid={cid}（{e}）")),
            }
        }
        let (status, note) = if !failed.is_empty() && done.is_empty() && skipped.is_empty() {
            (
                "fail".to_string(),
                format!(
                    "IMS 激活失败：{}（有些固件/卡不许手动激活 IMS，不影响数据上网）",
                    failed.join("；")
                ),
            )
        } else if !failed.is_empty() {
            (
                "ok".to_string(),
                format!(
                    "IMS 部分成功（已激活 cid={}；失败：{}）",
                    done.join(","),
                    failed.join("；")
                ),
            )
        } else if !done.is_empty() {
            ("ok".to_string(), format!("已激活 cid={}", done.join(",")))
        } else {
            (
                "ok".to_string(),
                format!("已激活（cid={}）", skipped.join(",")),
            )
        };
        ImsActivateResult { status, note }
    }
}

// ---------- Modem：USB 类型 / 拨号状态机 ----------

/// USB 类型识别缓存时长。
const DIAL_TYPE_TTL: Duration = Duration::from_secs(30);

impl Modem {
    /// 识别模组当前的 USB 类型（页面「模块 USB 类型」卡片）。
    ///
    /// 三条路都会走一遍（都只是本地读取/一条 AT，很便宜），各补各的信息：
    /// ① 问固件 `AT+QCFG="usbnet"`；② 读 USB 描述符 → VID:PID、接口类码；
    /// ③ 读主机侧网卡的驱动。
    /// 30 秒内重复调用走缓存（`force=true` 强制重认）。
    pub fn usb_type(&self, force: bool) -> DialTypeInfo {
        if !force {
            let cache = self.dial_type.lock().unwrap();
            if let Some((info, at)) = cache.as_ref() {
                if at.elapsed() < DIAL_TYPE_TTL {
                    return info.clone();
                }
            }
        }
        let mut info = DialTypeInfo {
            modem_id: self.id,
            kind: "unknown".into(),
            source: "none".into(),
            probed_at: rfc3339(unix_now()),
            ..DialTypeInfo::default()
        };

        // ① 固件自己说（移远系：0=QMI/NDIS、1=ECM、2=MBIM、3=RNDIS、5=NCM）
        let st = self.usbnet();
        if st.supported && !st.value.is_empty() {
            info.value = st.value.clone();
            info.source = "at".into();
            info.confident = true;
            info.name = usbnet_mode_name(&info.value).to_string();
            info.query_cmd = "AT+QCFG=\"usbnet\"".into();
        }

        // ② USB 描述符：VID:PID / 产品名 / 接口类码（AT 成功时也读，页面那两格要显示）
        info.descriptor = usb_descriptor_for_port(&self.port());

        // ③ 主机侧网卡的驱动（本地 sysfs，不发 AT）
        //
        // 优先看**这个模组 USB 设备下的网卡**（多模组时不会拿别人的卡来判），
        // 找不到再退回全局扫描。
        info.host_iface = iface_hint_for_port(&self.port()).or_else(host_iface_hint);

        // 取值顺序：AT（最权威）→ 主机侧驱动 → USB 描述符 → 机型兜底
        //
        // 为什么把「驱动」提到描述符之前：**驱动名比类码确定**。
        // 实测 FM350-GL 的接口是 `02/02/ff`(ACM) + `0a/00/00`(Data) + `ff/42/01`(私有 RNDIS)，
        // 没有任何标准 RNDIS 类码（`ef/04`），而主机侧 `rndis_host` 一眼就是 RNDIS。
        if info.value.is_empty() {
            if let Some(h) = info.host_iface.as_ref() {
                if !h.value.is_empty() {
                    info.value = h.value.clone();
                    info.source = "hostiface".into();
                    info.confident = true;
                    info.note = format!(
                        "按**主机侧网卡的驱动**判定：{} ← {}（{}）",
                        h.iface,
                        h.driver,
                        usbnet_mode_name(&h.value)
                    );
                }
            }
        }
        if info.value.is_empty() {
            if let Some(d) = info.descriptor.as_ref() {
                if let Some(v) = classify_usb_classes(&d.classes) {
                    info.value = v.to_string();
                    info.source = "descriptor".into();
                    info.confident = true;
                }
            }
        }
        // ④ 机型兜底：350 系列（FM350 / RW350）的 RNDIS 是**厂商私有接口**
        //    （`ff/42/01`），标准类码与驱动都拿不到时按 RNDIS 处理 —— 有实机依据。
        if info.value.is_empty() && super::modem::is_fibocom_350(&self.model().unwrap_or_default())
        {
            info.value = "3".into();
            info.source = "model".into();
            info.note = "350 系列（FM350 / RW350）的 RNDIS 走厂商私有接口（ff/42/01），\
依机型判定为 RNDIS"
                .into();
        }
        if info.value.is_empty() {
            if let Some(d) = info.descriptor.as_ref() {
                if has_vendor_interface(&d.classes) {
                    // 只有厂商自定义接口，没有标准数据类 → 按 QMI/NDIS 推断
                    info.value = "0".into();
                    info.source = "descriptor".into();
                    info.note = "USB 接口里没有 ECM/MBIM/NCM/RNDIS 数据类（只有厂商自定义接口），按 QMI/NDIS 推断".into();
                }
            }
        }

        // 协议名：先按本机取值表里的名字（跨厂商关键），再按 usbnet 取值，再看主机侧驱动
        info.kind = dial_kind_from_name(&info.name);
        if info.kind.is_empty() {
            info.kind = dial_kind_of(&info.value);
            if info.kind == "unknown" {
                if let Some(h) = info.host_iface.as_ref() {
                    info.kind = dial_kind_from_name(&h.driver);
                }
            }
        }
        if info.descriptor.is_some() || info.host_iface.is_some() {
            info.bus = "usb".into();
        }
        // 展示名：本机取值表的 Name 优先，否则用协议名（QMI/ECM/…）
        if info.name.is_empty() {
            info.name = dial_kind_label(&info.kind);
        }
        // 拨号方式：先按取值查（移远口径），跨厂商的按协议查
        info.dial = dial_type_by_value(&info.value).or_else(|| dial_type_by_kind(&info.kind));

        if info.value.is_empty() && info.bus != "pcie" {
            info.note =
                "未能识别 USB 类型：固件不支持 AT+QCFG=\"usbnet\"，也没有读到 USB 描述符".into();
            if let Some(h) = info.host_iface.as_ref() {
                if !h.driver.is_empty() {
                    info.note = format!(
                        "主机侧网卡 {} 由 {} 驱动（该驱动不能唯一确定协议），USB 类型仍未能识别",
                        h.iface, h.driver
                    );
                }
            }
        }
        if info.kind.is_empty() {
            info.kind = "unknown".into();
        }
        // ④ 支持清单：本型号在 USB / PCIe 两种形态下支持哪些数据协议（页面直接显示）
        if let Some(e) = crate::modem::catalog::lookup(&self.model().unwrap_or_default()) {
            info.catalog_model = e.model.clone();
            info.catalog_usb = e.usb.clone();
            info.catalog_pcie = e.pcie.clone();
        }
        *self.dial_type.lock().unwrap() = Some((info.clone(), Instant::now()));
        info
    }

    /// 当前拨号状态（对外给状态时顺手算一下「已连接多久」）。
    ///
    /// 另外补两件「不发 AT 的本地事实」：
    /// - `host_iface` 为空时按**这个模组 USB 设备下的网卡**填上（idle 也有值）；
    /// - `host_ips` 为空时从同一张网卡的 sysfs 快照里取地址。
    ///
    /// 为什么要在 idle 时补：自动组网（`auto_wan`）早就把 `modem<id>` 建起来、
    /// 地址也拿到了，但状态机仍是 `idle`（没手动拨过号）—— 早先这两格只在
    /// `connected` 时才填，页面上「主机侧网卡」永远是 `-`，看着像没读到数据。
    /// 用户是否点过「断开」（`manual_stop`）。只读内存状态：不发 AT、不查网卡，
    /// 供自动组网每轮做「别再补 ifup」这类轻量判断（见 B-P2-7）。
    pub fn manual_stopped(&self) -> bool {
        self.dial_state
            .lock()
            .map(|s| s.manual_stop)
            .unwrap_or(false)
    }

    pub fn dial_status(&self) -> DialState {
        let mut st = self.dial_state.lock().unwrap().clone().normalized();
        st.modem_id = self.id;

        // ① 本程序没记录过数据网卡时，按**这个模组的 USB 设备**推一块出来。
        if st.host_iface.trim().is_empty() {
            let names = usb_netifs_for_port(&self.port());
            // QMAP：地址在 mux 口（`wwan0_1`）上，优先它
            let pick = names
                .iter()
                .find(|n| crate::netprov::provision::qmap_mode(n) == 1)
                .or_else(|| names.first());
            if let Some(n) = pick {
                st.host_iface = n.clone();
            }
        }

        // ② 补地址。只查**这一块**网卡（带 5 秒缓存），
        //    不再遍历 `dial_iface_snapshot()` 的所有候选 —— 那会 N 次 fork。
        //    `manual_stop`（用户刚断开）时不补：网卡上的旧地址要等 netifd 收尾才掉，
        //    补回来会让页面在「已断开」的同时顶着上一个会话的地址，看着像没断开。
        if st.host_ips.is_empty() && !st.host_iface.is_empty() && !st.manual_stop {
            st.host_ips = iface_addrs_cached(&st.host_iface);
        }

        // ③ 状态机没结论（`idle` = 本程序从没下发过拨号）时，
        //    用**实际链路事实**给出结论。
        //
        //    这是用户报的「拨号链路状态读不到」的根因：这台机器上 `eth2`
        //    是 netifd 按 UCI（`modem0` proto=static）拉起来的，地址 10.42.0.16
        //    真实可用、默认路由也在走它 —— 但本程序没拨过号，状态机停在 idle，
        //    页面就显示「未拨号」。
        //
        //    判据刻意**不看** `operstate == up`：接口 UP 只说明链路层在，
        //    不代表拿到了地址（DHCP 失败、静态配置写错都会 UP 但没 IP）。
        //
        //    ⚠️ `manual_stop`（用户刚点过「断开」）必须挡在门外：断开后网卡上的
        //    地址不会立刻消失（netifd 的 teardown 与我们的 `flush_stale` 都要
        //    几十毫秒到几秒），而这里只看「网卡有没有地址」—— 不挡的话，
        //    用户点断开后页面显示 idle，下一拍又被改判成 connected，
        //    看上去就是「断开没生效、自己又连上了」。
        if st.state == DIAL_IDLE && !st.manual_stop {
            st.state = if st.host_iface.is_empty() {
                // 连该看哪块网卡都不知道（模组没插好 / 驱动没绑）
                DIAL_UNKNOWN.to_string()
            } else if st.host_ips.is_empty() {
                // 网卡在、但没拿到地址 → 链路没起来
                DIAL_DISCONNECTED.to_string()
            } else {
                // 有地址 ⇒ 链路真的通了。标注「不是本程序拨的」，排障时一眼能分清
                st.link_source = "netifd".to_string();
                DIAL_CONNECTED.to_string()
            };
            st.state_text = dial_state_text(&st.state);
        } else if st.link_source.is_empty() && !st.host_ips.is_empty() {
            // 本程序拨的（状态机已经给出结论），且有地址
            st.link_source = "modemd".to_string();
        }

        // ④ 主机侧地址拆成 v4 / v6。
        //
        //    页面「IPv4 / IPv6 本机地址」读的是 `ipv4` / `ipv6` 两个字段，
        //    而这条链路是 netifd 拉起来的、`dial_state` 里这两个字段没人填
        //    （它们原本只在本程序自己拨号时写入）—— 于是页面明明有地址却显示
        //    「未分配」。`host_ips` 里是网卡上的真实地址（含 /前缀长度），
        //    在这里拆开填进去，前端一行不用改。
        if st.host_ips.iter().any(|a| !a.trim().is_empty()) {
            let take = |pred: &dyn Fn(&str) -> bool, cur: &mut String| {
                if !cur.is_empty() {
                    return;
                }
                if let Some(a) = st.host_ips.iter().find(|a| pred(a)) {
                    *cur = a.split('/').next().unwrap_or(a).trim().to_string();
                }
            };
            take(&|a| !a.contains(':'), &mut st.ipv4);
            take(&|a| a.contains(':'), &mut st.ipv6);
        }

        // ⑤ 在线时长：**跟随 netifd 接口时间**（`ifstatus modem<id>` 的 `uptime`）。
        //
        //    这是用户报「连接时间显示不正常」的根因：早先时长有两个来源，都与
        //    「接口时间」对不上 ——
        //      · 模组会话 `connected_at`：重拨 / 接口重建后，会话起点和接口真实
        //        在线时间不是一回事（接口可能比拨号后的会话更早或更晚起来）；
        //      · 内存观测起点 `link_since`：modemd 一重启就归零，只是「本程序
        //        观察到它在线至今」，不是接口在线时长。
        //    netifd 的接口 uptime 才是权威的「这条链路起来了多久」，且跨 modemd
        //    重启保持正确。拿不到（接口非本程序所建 / ifstatus 失败）才回退。
        if st.state == DIAL_CONNECTED {
            let iface = crate::netprov::iface_name(self.id);
            if let Some(up) = netifd_iface_uptime_cached(&iface) {
                st.elapsed_sec = up as i64;
            } else if st.connected_at.is_empty() {
                // 没有 netifd 接口可查（用户手工搭的链路）⇒ 退回观测起点
                let mut g = self.link_since.lock().unwrap_or_else(|e| e.into_inner());
                let since = *g.get_or_insert_with(Instant::now);
                st.elapsed_sec = since.elapsed().as_secs() as i64;
            }
            // else：connected_at 有值但取不到接口 uptime ⇒ 保留 normalized() 已算的会话时长
        } else {
            // 断开就清基线：下次连上重新起算，避免把断线期间也算进去
            *self.link_since.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }

        // ⑥ 驱动/通信类型（RNDIS / QMI / MBIM…）。
        //
        //    同样只有「本程序自己拨号」时才填过，netifd 拉起的链路是空的。
        //    走 `usb_type(false)`：命中 30 秒缓存就立即返回，未命中才探测一次
        //    （探测内部用的 `usbnet()` 也有 30 秒缓存，不会每次轮询都发 AT）。
        if st.kind.is_empty() {
            let t = self.usb_type(false);
            if t.kind != "unknown" && !t.kind.is_empty() {
                st.type_name = if t.name.is_empty() {
                    t.kind.to_ascii_uppercase()
                } else {
                    t.name.clone()
                };
                st.kind = t.kind.clone();
            } else {
                // 明确说「识别不出来」，比让页面显示 `-` 有用
                st.type_name = "未能识别（设备未上报）".to_string();
            }
        }

        // ⑦ 链路阶段：`state` 之外再给一层「网络真的通了吗」。
        //
        //    只在连接态算（其它态没有意义）；默认路由读 /proc/net/route，
        //    不 fork —— dial_status 是所有出口的必经之路（HTTP/WS/snapshot），
        //    每次都 fork 一次 `ip route` 不可接受。
        st.phase = match st.state.as_str() {
            s if s == DIAL_CONNECTED => {
                // 逐族检查：v4 与 v6 的路由表独立，双栈下「v4 路由没了、v6 还在」
                // 是实测出现过的（eth2 删掉 v4 默认路由后其 v6 默认路由不受影响）。
                // 混在一起判会把「v4 已经出不去」掩盖成 online。
                let iface = st.host_iface.trim();
                let has_v4 = st.host_ips.iter().any(|a| !a.contains(':'));
                let has_v6 = st.host_ips.iter().any(|a| a.contains(':'));
                let route_ok = (!has_v4 || crate::netprov::route::has_default_via_family(iface, 4))
                    && (!has_v6 || crate::netprov::route::has_default_via_family(iface, 6));
                phase_for_connected(!iface.is_empty(), !st.host_ips.is_empty(), route_ok)
                    .to_string()
            }
            s if s == DIAL_DIALING => PHASE_DIALING.to_string(),
            s if s == DIAL_FAILED => PHASE_FAILED.to_string(),
            _ => PHASE_IDLE.to_string(),
        };
        st.phase_text = dial_phase_text(&st.phase);
        st
    }

    /// 模组上报的本机 IPv4（**不发 AT**：拨号状态 → 网络查询缓存）。
    pub fn dial_state_ipv4(&self) -> String {
        let st = self.dial_state.lock().unwrap().ipv4.trim().to_string();
        if !st.is_empty() {
            return st;
        }
        self.own_ipv4_cache
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_default()
    }

    /// 补一条 `AT+CGPADDR` 读本机 IPv4（**会占串口**，只在状态里没有值时才该调用）。
    ///
    /// cid 用拨号状态里那条，没拨过号就退回 [`DEFAULT_DATA_CID`]。
    pub fn query_own_ipv4(&self) -> Result<String> {
        let cid = self.dial_state.lock().unwrap().cid;
        let cid = if cid > 0 { cid } else { DEFAULT_DATA_CID };
        let (ipv4, _) = self.query_pdp_addrs(cid)?;
        if !ipv4.trim().is_empty() {
            *self.own_ipv4_cache.lock().unwrap() = Some(ipv4.trim().to_string());
        }
        Ok(ipv4)
    }

    /// 模组上报的本机 IPv6（**不发 AT**：拨号状态 → 网络查询缓存）。
    ///
    /// 注意：`AT+CGPADDR` 的 v6 位在只拿到 IPv4 时也会回一个「只有接口标识、
    /// 前缀全零」的残值（实机 `::18df:9a01:f982:815a`）。这里**不**做过滤：
    /// 调用方（`netprov::v6::usable_static_v6`）才知道那份残值能不能用。
    pub fn dial_state_ipv6(&self) -> String {
        let st = self.dial_state.lock().unwrap().ipv6.trim().to_string();
        if !st.is_empty() {
            return st;
        }
        self.own_ipv6_cache
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_default()
    }

    /// 补一条 `AT+CGPADDR` 读本机 IPv6（**会占串口**，只在状态里没有值时才该调用）。
    ///
    /// 新鲜结果同时写回拨号状态：`dial_state_ipv6` 先读状态、后读缓存，
    /// 只更新缓存的话状态里的旧值/残值会永远盖住这次查询 —— 组网就再也
    /// 看不到模组后来才拿到的 IPv6（实机 FM350 晚分配 v6 的根因之一）。
    pub fn query_own_ipv6(&self) -> Result<String> {
        let cid = self.dial_state.lock().unwrap().cid;
        let cid = if cid > 0 { cid } else { DEFAULT_DATA_CID };
        let (_, ipv6) = self.query_pdp_addrs(cid)?;
        let ipv6 = ipv6.trim().to_string();
        if !ipv6.is_empty() {
            *self.own_ipv6_cache.lock().unwrap() = Some(ipv6.clone());
            self.dial_update(|s| s.ipv6 = ipv6.clone());
        }
        Ok(ipv6)
    }

    /// 用一次网络查询的结果校准拨号状态（**不额外发 AT**）。
    ///
    /// 拨号卡片要显示的「在用 APN / 本机地址 / 主机网卡」与「网络」卡片本来就是同一批数据，
    /// 周期推送里那段查询顺手同步过来就行，页面不用为了这几个字段再占一次串口。
    /// 只在已拨号（拨号中/已连接）时同步；没拨过号就不去动状态。
    pub fn sync_dial_state(&self, st: &super::network::NetworkStatus) {
        // 运营商证据顺手入缓存：原生拨号器托管（reconcile_native_one）在
        // 「协调器线程不发 AT」的约束下，识别运营商只能用这里存的事实
        // （名称 / PLMN，带时间戳；过期证据不用于 APN 决策）。
        self.note_carrier_evidence(st);
        // 模组上报的本机地址与"我们有没有拨过号"无关：设备可能是在开机前就由
        // 别的路径（厂商脚本 / 上次会话）激活了 PDP。组网（`netprov`）正是靠这份
        // 地址给 350 系列配 static 接口 —— 早先整段被 `state != CONNECTED` 挡住，
        // 结果 idle 时永远拿不到地址，接口只能干等 DHCP（实测 FM350 不给）。
        if let Some(v4) = st.ipv4.as_deref() {
            if !v4.is_empty() {
                *self.own_ipv4_cache.lock().unwrap() = Some(v4.to_string());
            }
        }
        if let Some(v6) = st.ipv6.as_deref() {
            if !v6.is_empty() {
                *self.own_ipv6_cache.lock().unwrap() = Some(v6.to_string());
            }
        }
        self.dial_update(|s| {
            if let Some(apn) = st.apn.as_deref() {
                // 固件常把 IMS / SOS 等内部上下文列在最前；那不是数据 APN，
                // 原生拨号拿它去 WDS Start / MBIM CONNECT 会被拒（B-P1-4）。
                if !apn.is_empty() && !is_internal_apn(apn) && apn != s.apn {
                    s.apn = apn.to_string();
                }
            }
            if let Some(v4) = st.ipv4.as_deref() {
                if !v4.is_empty() && v4 != s.ipv4 {
                    s.ipv4 = v4.to_string();
                }
            }
            if let Some(v6) = st.ipv6.as_deref() {
                if !v6.is_empty() && v6 != s.ipv6 {
                    s.ipv6 = v6.to_string();
                }
            }
            // 主机侧网卡只做「归属校验」：记录里的网卡必须是**这个模组 USB
            // 设备下的**，不是就换成 USB 枚举里的（优先 QMAP mux 口）。
            //
            //    早先是 `pick_dial_iface(猜名快照)`—— 实机把 SoC 有线口 eth1
            //    覆盖进了 host_iface，页面带着主路由的地址冒充模组链路。
            //    另外这里也顺带把「空的就补上」覆盖了（主机侧拨号器起来后
            //    网卡才出现；idle 时不进来，避免板载口混入）。
            if s.state != DIAL_CONNECTED && s.state != DIAL_DIALING {
                return;
            }
            let names = usb_netifs_for_port(&self.port());
            if names.is_empty() {
                return; // 模组 USB 下没有任何网卡：维持现状，不猜
            }
            let belongs = names.contains(&s.host_iface);
            if !belongs || s.host_iface.trim().is_empty() {
                let pick = names
                    .iter()
                    .find(|n| crate::netprov::provision::qmap_mode(n) == 1)
                    .unwrap_or(&names[0]);
                s.host_iface = pick.clone();
                s.host_ips = iface_addrs_cached(pick);
            } else if s.host_ips.is_empty() {
                s.host_ips = iface_addrs_cached(&s.host_iface);
            }
        });
    }

    /// 查这家厂商在当前平台上的数据通道配方（ECM / RNDIS / NCM 专用）。
    ///
    /// 平台取自**支持清单**（`catalog`）的 `platform` 列 —— 与识别用的是同一张表，
    /// 不用再从 ATI 文本里猜。型号不在清单里 ⇒ 平台为空 ⇒ 通用 3GPP 路径。
    pub(crate) fn data_channel_for(&self, kind: &str, cid: i32) -> datacall::DataChannel {
        let model = self.model().unwrap_or_default();
        let platform = crate::modem::catalog::lookup(&model)
            .map(|e| e.platform.clone())
            .unwrap_or_default();
        let ctx = datacall::DataCallCtx {
            kind,
            platform: &platform,
            model: &model,
            cid,
        };
        datacall::plan(self.vendor(), &ctx)
    }

    /// 拨号状态里记着的 USB 类型（不发 AT，只读缓存）。没拨过号就是空串。
    ///
    /// `pub(crate)`：拨号器托管靠它判断「这个模组要不要跑拨号器」，
    /// 而且**不能**为了这个去发 AT —— 组网循环的边界是「不额外发 AT」。
    pub(crate) fn cached_dial_kind(&self) -> String {
        self.dial_state.lock().unwrap().kind.trim().to_string()
    }

    /// 拨号器托管要的「这个模组是什么链路」：没有就探测一次再答。
    ///
    /// `cached_dial_kind` 只回答「拨号状态里记了什么」—— 它**只在拨过号、
    /// 或页面拉过 `/api/dial`（`dial_status` 的 ⑥）之后才有值**。而内置拨号器
    /// 托管恰恰要在「从没拨过号」时判断要不要拉起：用户插上 QMI/MBIM 模组后
    /// 没点拨号、页面也没开，`dial_state.kind` 是空串，`native_takes` 于是把
    /// 每个模组都判成「不归内置拨号器管」，拨号器**永远不启动** —— 这是
    /// 「检测到支持的模组却不起拨号」的根因：把拨号的**产物**当成了拨号的
    /// **前置条件**（鸡生蛋）。
    ///
    /// 探测走 `usb_type(false)`：它自带 30 秒缓存（组网循环本来就会调它，
    /// 命中缓存时一个 AT 都不发），所以不会突破「不额外发 AT」的边界。
    /// 探到了按 `dial_status` ⑥ 的同一口径回写 `kind` / `type_name`，
    /// **但不碰 `state`**：没拨号就是没拨号，不能因为探明了链路类型就
    /// 假装在拨。探不到（unknown / 空）返回空串，调用方按「不接管」处理。
    ///
    /// 唯一调用方是 `runtime::dialer`（`#[cfg(unix)]`）：Windows 侧没有
    /// sysfs / 控制口，编译目标上它无人使用，与 `pcidev.rs` 同款处理。
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn ensure_dial_kind(&self) -> String {
        let cached = self.cached_dial_kind();
        if !cached.is_empty() {
            return cached;
        }
        let t = self.usb_type(false);
        if t.kind.is_empty() || t.kind == "unknown" {
            return String::new();
        }
        self.dial_update(|s| {
            if s.kind.is_empty() {
                s.kind = t.kind.clone();
                if s.type_name.is_empty() {
                    s.type_name = if t.name.is_empty() {
                        t.kind.to_ascii_uppercase()
                    } else {
                        t.name.clone()
                    };
                }
            }
        });
        t.kind
    }

    /// 在锁内改状态。
    fn dial_update(&self, f: impl FnOnce(&mut DialState)) {
        let mut st = self.dial_state.lock().unwrap();
        f(&mut st);
    }

    /// 外部模块追加一步过程记录（例如断开后的网卡清理）。
    pub(crate) fn note_step(&self, name: &str, ok: bool, info: &str) {
        self.dial_step(name, ok, info);
    }

    /// 追加一步过程记录（页面按顺序显示，失败那一步一眼能看到）。
    fn dial_step(&self, name: &str, ok: bool, info: &str) {
        self.dial_update(|s| {
            s.steps.push(DialStep {
                name: name.to_string(),
                ok,
                info: info.to_string(),
                at: rfc3339(unix_now()),
            });
        });
    }

    /// 记下失败原因、把状态置成 failed。
    fn dial_fail(&self, err: &str) -> DialState {
        self.dial_update(|s| {
            s.state = DIAL_FAILED.to_string();
            s.state_text = dial_state_text(DIAL_FAILED);
            s.last_error = err.to_string();
        });
        self.dial_status()
    }

    /// 带代次门禁的失败提交：代次变了就**不写** failed（新意图已经接管状态）。
    ///
    /// 与 [`Self::dial_fail`] 的差别只在「写不写状态」——错误信息照样由调用方返回，
    /// 让这次操作自己报告失败，而不是把别人刚设定的状态改掉。
    fn dial_fail_guarded(&self, epoch: u64, err: &str) -> DialState {
        if self.dial_epoch_is(epoch) {
            self.dial_fail(err)
        } else {
            // 代次已变：**不写**状态，但返回给本次调用方的快照要带上失败原因，
            // 否则调用方 `msg(st.last_error)` 会拿到空串（页面只看到一句空白错误）。
            let mut st = self.dial_status();
            if st.last_error.trim().is_empty() {
                st.last_error = err.to_string();
            }
            st
        }
    }

    /// 提交门禁：代次变了说明有更新的连接意图（用户断开 / 新拨号 / 后端切换），
    /// 本次慢操作的结果作废。
    ///
    /// 只挡「写状态」，不打断在途 AT 收发 —— 串口上已经发出去的字节收不回来，
    /// 强行中断只会留下半条应答。作废后由新意图的持有者决定下一步。
    fn dial_stale(&self, epoch: u64) -> Result<()> {
        if self.dial_epoch_is(epoch) {
            Ok(())
        } else {
            Err(msg(
                "拨号流程已被更新的操作取代（用户断开或新的拨号请求），本次结果作废",
            ))
        }
    }

    // ---------- 统一生命周期：状态写入点（native 后端 / 外部断链） ----------

    /// 原生后端（QMI/MBIM）数据呼叫建立成功：写权威连接状态。
    ///
    /// ## 为什么必须由后端回调
    ///
    /// QMI/MBIM 的 `Modem::dial()` 只做「交办」（发 AT 会顶掉承载），真正的会话
    /// 由 `runtime/dialer` 在后续轮次建。早先这条路径**没有任何人**把
    /// `DialState.state` 写成 `connected` —— 页面于是永远停在「拨号中」。
    /// 现在由后端在会话确认后回调这里，代次作为门禁。
    ///
    /// 返回 `false` = 代次已变（用户刚断开 / 换了拨号请求），调用方应**立刻拆掉**
    /// 刚建好的会话，而不是让一个没人要的连接挂在模组上。
    pub(crate) fn note_native_up(&self, epoch: u64, backend: &str, note: &str) -> bool {
        if !self.dial_epoch_is(epoch) {
            return false;
        }
        self.dial_update(|s| {
            s.state = DIAL_CONNECTED.to_string();
            s.state_text = dial_state_text(DIAL_CONNECTED);
            s.connected_at = rfc3339(unix_now());
            s.last_error = String::new();
            s.backend = backend.to_string();
            s.manual_stop = false; // 后端在跑会话 = 用户没在断开
            s.stop_reason.clear(); // 跑起来了：上一次「为什么没拨」的结论已失效
            s.steps.push(DialStep {
                name: "主机侧数据呼叫已建立".into(),
                ok: true,
                info: note.to_string(),
                at: rfc3339(unix_now()),
            });
        });
        true
    }

    /// 重启后恢复「用户已经断开」的意图（B-P2-8）。
    ///
    /// `manual_stop` 只在内存里，进程重启就丢；协调器首轮从
    /// `dial_intent.json` 读回来后再调本函数。**只恢复门禁**，不猜链路状态：
    /// 真连着的话，地址/阶段字段会由 `dial_status()` 的实测部分给出。
    pub(crate) fn restore_manual_stop(&self, stop_reason: &str) {
        let reason = if stop_reason.trim().is_empty() {
            "manual_stop".to_string()
        } else {
            stop_reason.trim().to_string()
        };
        self.dial_update(|s| {
            s.manual_stop = true;
            s.stop_reason = reason;
            if s.state == DIAL_CONNECTED || s.state == DIAL_DIALING {
                s.state = DIAL_IDLE.to_string();
                s.state_text = dial_state_text(DIAL_IDLE);
            }
        });
    }

    /// 原生后端掉线 / 被重建：把状态从 connected 拉回 dialing（准备重拨）并记原因。
    ///
    /// 与 [`Self::hangup`] 的区别：那不是「人」的意图，**不能**置 `manual_stop`
    /// （否则统一调度会把它当成用户断开，再也不重拨）。
    pub(crate) fn note_native_down(&self, epoch: u64, reason: &str) -> bool {
        if !self.dial_epoch_is(epoch) {
            return false;
        }
        self.dial_update(|s| {
            s.state = DIAL_DIALING.to_string();
            s.state_text = dial_state_text(DIAL_DIALING);
            s.connected_at = String::new();
            s.last_error = reason.to_string();
            s.steps.push(DialStep {
                name: "主机侧数据呼叫断开".into(),
                ok: false,
                info: reason.to_string(),
                at: rfc3339(unix_now()),
            });
        });
        true
    }

    /// 会话被**策略**停掉（拨号总开关关闭 / host_dial 关闭 / 门禁命中）：状态落到 disconnected。
    ///
    /// 与 [`Self::note_external_break`] 的区别：那个是「马上会重拨」（dialing），
    /// 这个是「按你的要求不再拨」，所以停在 disconnected，且**不置** manual_stop
    /// （开关关着本来就由 `auto_connect_allowed` 拦住，无需伪装成用户断开）。
    ///
    /// `code` 是稳定原因代码（见 `runtime::dialer::gate`），`why` 是给人看的说明。
    /// 原因没变且已经是 disconnected 时**不重复写**：协调器每 15 秒一轮，重复写
    /// 会把 `steps` 撑成几百条同文条目，页面日志没法看。
    pub(crate) fn note_stopped(&self, code: &str, why: &str) {
        self.dial_update(|s| {
            let unchanged = s.stop_reason == code && s.state == DIAL_DISCONNECTED;
            if s.state == DIAL_CONNECTED || s.state == DIAL_DIALING {
                s.state = DIAL_DISCONNECTED.to_string();
                s.state_text = dial_state_text(DIAL_DISCONNECTED);
                s.connected_at = String::new();
                s.backend = String::new();
            }
            if unchanged {
                return;
            }
            s.stop_reason = code.to_string();
            s.last_error = why.to_string();
            s.steps.push(DialStep {
                name: "连接已停止".into(),
                ok: true,
                info: format!("{why}（{code}）"),
                at: rfc3339(unix_now()),
            });
        });
    }

    /// 外部原因确认链路已断（模组重启 / 切 usbnet / 进飞行模式）。
    ///
    /// 作废在途流程（代次 +1）并把状态拉回 dialing：统一调度下一轮会按退避重拨。
    /// **不置 `manual_stop`** —— 这不是用户的断开意图；飞行模式下重拨会失败并
    /// 进入退避，关掉飞行模式时由 handler 清退避即可立刻恢复。
    pub(crate) fn note_external_break(&self, why: &str) {
        self.bump_dial_epoch();
        self.dial_update(|s| {
            if s.state == DIAL_CONNECTED || s.state == DIAL_DIALING {
                s.state = DIAL_DIALING.to_string();
                s.state_text = dial_state_text(DIAL_DIALING);
                s.connected_at = String::new();
            }
            if s.state == DIAL_IDLE {
                s.state = DIAL_DISCONNECTED.to_string();
                s.state_text = dial_state_text(DIAL_DISCONNECTED);
            }
            s.last_error = why.to_string();
            s.steps.push(DialStep {
                name: "链路被外部操作中断".into(),
                ok: false,
                info: why.to_string(),
                at: rfc3339(unix_now()),
            });
        });
    }

    /// 拉起原生会话前，把**模组侧还激活着的数据上下文**释放掉（`AT+CGACT=0`）。
    ///
    /// ## 为什么必须有这一步（移植自上游 `releaseHostDialDataContext`）
    ///
    /// 模组只有**一个数据承载**。固件自动连接、换卡 / 复位后的自拨、用户在
    /// 「APN 管理 / PDP 管理」里的激活，都会把它占住 —— 原生拨号器随后请求
    /// 数据呼叫就会被模组拒（实测 RM502Q-GL / FM160-CN：`requestSetupDataCall
    /// QMUXResult = 0x1, QMUXError = 0xe`；MBIM 则是 CONNECT Status=2 FAILURE、
    /// ActivationState 停在 Deactivated），会话永远建立不起来，页面上原生拨号器
    /// 一直「未运行」。上游在**每次**拉起拨号器之前都做这个释放，真机记录：
    /// 手工 `AT+CGACT=0,<cid>` 再重拨立刻就能通。
    ///
    /// 只动**非内部**（非 IMS / sos）的上下文；内部上下文是 VoLTE / IMS 短信的
    /// 前提，不碰。回读里看不到激活上下文时，把本进程上次拨号用的数据 cid 补一刀
    ///（上游同款兜底：进程重启后模组上可能还留着那条会话，「发一次也无害」）。
    /// 每个 cid 重试 3 次（间隔 1.5s）：固件可能直接拒（还在用），也可能回 OK 但
    /// 回读没跟上（上游 hostDialReleaseAttempts=3 / hostDialReleaseGap=1.5s）。
    ///
    /// 返回 `Some(说明)` 给日志 / 页面步骤；释放失败也照常返回说明 ——
    /// 调用方记日志后**照常拉起**（与上游一致：那时 Start 会再被拒一次，
    /// 由统一退避兜底，不在这里把链路判死）。
    pub(crate) fn release_host_dial_contexts(&self) -> Option<String> {
        const ATTEMPTS: usize = 3;
        const GAP: Duration = Duration::from_millis(1500);

        let st = self.params_refresh();
        let mut cids: Vec<i32> = st
            .contexts
            .iter()
            .filter(|c| c.active && !c.internal)
            .map(|c| c.cid)
            .collect();
        if cids.is_empty() {
            let last = self.dial_state.lock().unwrap().cid;
            if last > 0 {
                cids.push(last);
            }
        }
        if cids.is_empty() {
            return None;
        }

        let mut bad: Vec<String> = Vec::new();
        for cid in &cids {
            let mut ok = false;
            for attempt in 1..=ATTEMPTS {
                let resp = self.at_cmd_prio(Prio::Data, &format!("AT+CGACT=0,{cid}"));
                if is_ok(&resp) {
                    log::info!("原生拨号：模组侧数据上下文已释放 cid={cid}（第 {attempt} 次）");
                    ok = true;
                    break;
                }
                log::warn!(
                    "原生拨号：释放模组侧数据上下文 cid={cid} 失败（第 {attempt}/{ATTEMPTS} 次）：{}",
                    resp.trim()
                );
                if attempt < ATTEMPTS {
                    std::thread::sleep(GAP);
                }
            }
            if !ok {
                bad.push(format!("cid={cid}"));
            }
        }
        if !bad.is_empty() {
            return Some(format!(
                "模组侧数据上下文没能全停掉（{}）—— 两边抢同一个数据承载时原生拨号器会被拒",
                bad.join("、")
            ));
        }
        Some(format!(
            "已停掉模组侧数据上下文 cid={cids:?}（数据承载归内置原生拨号器，两边抢同一个承载会互相顶掉）"
        ))
    }

    /// 最近一次**实际拨号用过**的 APN（内部专用 APN 不算）。
    ///
    /// 读独立字段（`last_dial_apn`），不再读 `dial_state.apn` —— 后者会被
    /// 本次请求（可能留空）覆盖，也被 `CGCONTRDP` 的在用值刷新；两者共用
    /// 会让「四级回退」的第 2 级变成死代码（B-P1-4）。
    ///
    /// `pub(crate)`：拨号器托管要用它给 MBIM 补 `-s`（没 APN 拨号器直接退出）。
    pub(crate) fn last_dial_apn(&self) -> String {
        let apn = self
            .last_dial_apn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trim()
            .to_string();
        if apn.is_empty() || is_internal_apn(&apn) {
            return String::new();
        }
        apn
    }

    /// 读指定 cid 的本机地址（`AT+CGPADDR`）。
    ///
    /// 两条候选：不带 cid 的标准写法先试；被拒（实测 FM350-GL 的 `AT+CGPADDR`
    /// 直接回 ERROR，而 `AT+CGPADDR=2` 正常）再试带 cid 的写法。
    pub(super) fn query_pdp_addrs(&self, cid: i32) -> Result<(String, String)> {
        let mut resp = self.at_cmd_prio(Prio::Data, "AT+CGPADDR");
        if !is_ok(&resp) {
            resp = self.at_cmd_prio(Prio::Data, &format!("AT+CGPADDR={cid}"));
            if !is_ok(&resp) {
                return Err(msg(format!(
                    "模组拒绝 AT+CGPADDR（{}）",
                    resp.trim().lines().next().unwrap_or("")
                )));
            }
        }
        let (ipv4, ipv6) = parse_cgpaddr(&resp, cid);
        if ipv4.is_empty() && ipv6.is_empty() {
            return Err(msg(
                "模组未上报本机地址（链路可能还在协商，稍后点「刷新状态」再看）",
            ));
        }
        Ok((ipv4, ipv6))
    }

    /// 拨号。**按 USB 类型只走一种方式**：
    ///
    ///   QMI / MBIM → 数据呼叫归主机侧厂商拨号器（modemd 托管，见 `runtime/dialer/`）：
    ///                 这里只把 APN 落到状态里，由下一轮组网循环（≤15s）拉起拨号器；
    ///                 **不发** `AT+CGACT=1`（会把拨号器的唯一数据承载占掉）；
    ///   其它        → 写 APN（可选）→ 激活 PDP → 回读确认 → 读本机地址 → 找主机侧网卡。
    ///
    /// 同时只允许一个拨号流程在跑（拨号要连发几条 AT，两次并发会互相干扰串口应答）。
    /// 失败也把状态带回去（页面显示「卡在哪一步」），错误信息走返回值。
    pub fn dial(
        &self,
        req: &DialRequest,
        dial_enabled: bool,
        activate_ims: bool,
    ) -> Result<DialState> {
        // 拨号总开关（页面「拨号上网 → 拨号开关」）关掉时，手动拨号也一律拒
        if !dial_enabled {
            return Err(msg(self
                .dial_fail("拨号总开关已关闭：打开「拨号上网 → 拨号开关」后才会下发拨号指令")
                .last_error));
        }
        if self
            .dial_busy
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(msg("上一次拨号还在进行中，请稍候再试"));
        }
        // RAII：`dial_inner` 里任何一条 `?` 提前返回、甚至 panic，都要把 busy
        // 放掉。早先是手工 store(false)，一旦某条路径 panic 就永远 busy，
        // 之后所有拨号都被拒到进程重启（B-P2-4）。
        let _busy = DialBusyGuard {
            flag: &self.dial_busy,
        };
        self.dial_inner(req, activate_ims)
    }

    /// 是否有「用户显式点了拨号」的交办还没被协调器消费（见 `manual_dial_req`）。
    pub(crate) fn manual_dial_requested(&self) -> bool {
        self.manual_dial_req
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 消费一次「用户显式点了拨号」的交办（协调器真正开始建会话时调）。
    pub(crate) fn take_manual_dial_request(&self) -> bool {
        self.manual_dial_req
            .swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    /// 拨号主流程（busy 锁由 [`Self::dial`] 持有）。
    fn dial_inner(&self, req: &DialRequest, activate_ims: bool) -> Result<DialState> {
        // 本次拨号的连接代次：后面每个「要写成功状态」的地方都拿它比对。
        // 用户中途点断开（`hangup` 会 bump）或自动调度发起新一次拨号时，
        // 本流程继续把剩余 AT 发完，但**不允许**再改状态（见 `dial_stale`）。
        let epoch = self.bump_dial_epoch();
        let mut cid = req.cid;
        if cid <= 0 {
            cid = DEFAULT_DATA_CID;
        }
        if !valid_cid(cid) {
            return Err(msg(self
                .dial_fail_guarded(epoch, &format!("cid 必须在 0~42 之间，当前 {cid}"))
                .last_error));
        }
        let apn = req.apn.trim();
        let pdp_type = req.pdp_type.trim().to_uppercase();
        if !apn.is_empty() && !valid_apn(apn) {
            return Err(msg(self
                .dial_fail_guarded(
                    epoch,
                    &format!("APN 只能包含字母、数字与 . - _（当前 {apn:?}）"),
                )
                .last_error));
        }
        if !pdp_type.is_empty() && !valid_pdp_type(&pdp_type) {
            return Err(msg(self
                .dial_fail_guarded(
                    epoch,
                    &format!("PDP 类型只支持 IP / IPV6 / IPV4V6（当前 {pdp_type:?}）"),
                )
                .last_error));
        }

        // 先认总线 + 类型：它决定「主机侧谁来拨」，也写进状态里给页面看
        let info = self.usb_type(req.force);
        let host_setup = info
            .dial
            .as_ref()
            .map(|d| d.host_setup.clone())
            .unwrap_or_default();
        // `usb_type(force)` 可能耗数秒（重新枚举 USB 拓扑）。这期间用户点断开
        // （`hangup` bump 代次并置 manual_stop）或自动调度发起新一轮拨号 ——
        // 若继续写状态，下面的 manual_stop=false / state=dialing 会把断开意图
        // 顶掉（拨号↔断开竞态，B-P1-2）。代次失配 ⇒ 本次不再写任何状态。
        self.dial_stale(epoch)?;
        // 记住「上一次在用的 / 本次显式指定的 APN」，供空 APN 拨号回退
        // （MBIM 必须 `-s`、FM350 cid 停用后消失需补写）。必须在下面的
        // `dial_update` 覆盖 `s.apn` 之前读旧值；内部 APN 一律不记。
        {
            let prev = self
                .dial_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .apn
                .trim()
                .to_string();
            let mut slot = self
                .last_dial_apn
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !prev.is_empty() && !is_internal_apn(&prev) {
                *slot = prev;
            }
            if !apn.is_empty() && !is_internal_apn(apn) {
                *slot = apn.to_string();
            }
        }
        self.dial_update(|s| {
            s.state = DIAL_DIALING.to_string();
            s.state_text = dial_state_text(DIAL_DIALING);
            s.cid = cid;
            s.apn = apn.to_string();
            s.pdp_type = pdp_type.clone();
            s.kind = info.kind.clone();
            s.type_name = info.name.clone();
            s.host_setup = host_setup.clone();
            // 谁负责这次连接：QMI/MBIM 交给内置拨号器（native-*），其余走 AT 配方。
            // 页面/排障靠它区分「已交办」与「AT 已发完」两种 dialing。
            s.backend = if wan_host_dial_by_daemon(&info.kind) {
                format!("native-{}", info.kind)
            } else {
                "at".to_string()
            };
            s.ipv4 = String::new();
            s.ipv6 = String::new();
            s.host_iface = String::new();
            s.host_ips = Vec::new();
            s.connected_at = String::new();
            s.last_error = String::new();
            s.steps = Vec::new();
            s.manual_stop = false; // 手动/自动拨号都会走到这里：用户以前的「断开」到此作废
            s.stop_reason.clear(); // 新的一轮：上一次门禁结论不再适用
        });

        // ① 写入 APN（可选：留空表示沿用模组里已有的配置）
        if !apn.is_empty() {
            let pt = if pdp_type.is_empty() {
                "IPV4V6"
            } else {
                &pdp_type
            };
            match self.set_apn(cid, pt, apn, false) {
                Ok(_) => self.dial_step(
                    "写入 APN（AT+CGDCONT）",
                    true,
                    &format!("cid={cid} {pt} {apn}"),
                ),
                Err(e) => {
                    // 不中断：上下文里可能已有可用 APN，先激活看看；失败原因留在步骤里
                    self.dial_step("写入 APN（AT+CGDCONT）", false, &e.to_string());
                }
            }
        } else {
            self.dial_step("写入 APN（AT+CGDCONT）", true, "沿用模组已有配置");
        }

        // ②a 清单形态核对：一致就不出声；不一致写一步（不拦截，见 `shape_note`）。
        if let Some(model) = self.model() {
            if let Some(e) = crate::modem::catalog::lookup(&model) {
                if let Some(note) = shape_note(&e.usb, &e.pcie, &info.kind) {
                    self.dial_step("形态与支持清单核对", true, &note);
                }
            }
        }

        // 与 QModem `at_dial()`（`modem_dial.sh:1285`，:1291 发 `AT+COPS=0,0`）的两处**有意差异**，
        // 上游在进厂商 case 之前会各发一条指令，本项目都不发：
        //
        // 1. `AT+COPS=0,0`（复位到自动选网）：本项目 `/api/params/netselect`
        //    支持手动锁定运营商（`AT+COPS=1,2,"<plmn>"`），每次拨号都无条件
        //    复位会把用户锁好的网冲掉 —— 上游没有手动锁网入口，感受不到这点。
        // 2. `AT+QCFG="nat",1/0`（移远，按 `donot_nat` 配置）：本项目主机侧
        //    接管 PDP 后自己路由（见 `netprov`），模组 NAT 开关与组网无关，
        //    留固件默认；要改的用户可在 AT 页面手动发。
        // 想对账上游行为时先看这里，别当成漏移植。

        // ② 按 USB 类型分派 —— 一台模组只走**一种**拨号方式。
        //
        // QMI/MBIM：数据呼叫归主机侧厂商拨号器（现在由 modemd 托管，见
        // `runtime/dialer`）。这里绝不能发 AT+CGACT=1：模组只有一个数据承载，
        // 模组侧先激活会把拨号器的请求顶掉（实测 RM502Q-GL：requestSetupDataCall
        // 被拒 QMUXError 0xe、wwan0 link_state 0）。
        //
        // 那这一步做什么？把**用户刚填的 APN** 落到状态里（上面 dial_update 已经
        // 做了），让下一轮组网循环的拨号器托管按它重新起拨号器（`-s <apn>`）。
        // 进程起来到拿到地址要几秒，所以这一步报的是「已交办」而不是「已连上」——
        // 页面随后由 dial 推送刷新。
        if wan_host_dial_by_daemon(&info.kind) {
            // ① 让出模组侧数据承载（移植自上游 dialByHostDialer 的第①步）：
            //    进程重启后模组上可能还留着上次激活的 cid；手动拨号前强制清一次，
            //    否则原生拨号器的 Start 会被模组拒（唯一数据承载被占）。
            let release_note = self.release_host_dial_contexts();
            match release_note.as_deref() {
                Some(note) => self.dial_step("释放模组侧数据承载（交给内置拨号器）", true, note),
                None => self.dial_step(
                    "释放模组侧数据承载（交给内置拨号器）",
                    true,
                    "模组侧没有我们激活的数据上下文",
                ),
            }
            // MBIM 没 APN 拨号器会直接退出：先拦，别记一个「已交办」再报错
            // （那样 steps 里留着一条 ok=true 的「交办」，跟 failed 状态自相矛盾）
            if info.kind.eq_ignore_ascii_case("mbim") && apn.is_empty() {
                let last = self.last_dial_apn();
                if last.is_empty() {
                    return Err(msg(self
                        .dial_fail_guarded(
                            epoch,
                            "MBIM 模式必须填 APN（拨号器没有 -s 会直接退出）。\
                             请在「拨号上网」里填上运营商给的 APN 再拨号。",
                        )
                        .last_error));
                }
            }
            self.dial_step(
                "交办给主机侧拨号器（托管中）",
                true,
                &format!(
                    "{} 类型：数据呼叫由 modemd 内置拨号器建立；APN {}；下一轮组网循环（15s）内拉起",
                    dial_kind_label(&info.kind),
                    if apn.is_empty() {
                        "沿用模组配置".to_string()
                    } else {
                        format!("= {apn}")
                    }
                ),
            );
            let st = self.dial_status();
            log::info!(
                "模组 id={}（{}）：数据呼叫交办给主机侧拨号器，APN={}",
                self.id,
                info.kind,
                if apn.is_empty() {
                    "（沿用模组配置）".to_string()
                } else {
                    apn.to_string()
                }
            );
            // 这次是**人**点的（自动路径不会调到这里）：留一个一次性标记，
            // 协调器在 `[net] auto_dial` 关闭时据此放行这一次建会话（B-P2-5）。
            self.manual_dial_req
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return Ok(st);
        }

        // ② 激活数据通道。配方按「厂商 × 平台」查（见 `vendor::datacall`）：
        //    FM350 MTK / 芯讯通只认 AT+CGACT，移远/华为/美格等必须先发私有指令，
        //    否则 PDP 显示 active 而网卡一直没有 carrier。
        let plan = self.data_channel_for(&info.kind, cid);
        let mut st_err = None;
        let mut st = self.params_refresh();
        if plan.pdp_first {
            // 发激活指令前再确认一次意图：用户可能刚点了断开（hangup 已 bump）。
            // 检查与发送之间只有微秒级窗口，实机竞态已收敛到可接受范围。
            self.dial_stale(epoch)?;
            st_err = self.set_pdp(cid, true, req.reconnect).err();
            st = self.params_refresh();
            if st_err.is_some() && apn.is_empty() {
                // ⚠️ 实测 FM350-GL：AT+CGACT=0,<cid> 之后该 cid 会从 AT+CGDCONT? 里消失，
                // 于是「断开 → 拨号（APN 留空）」会报错。这时拿**上次用过（本来就从模组读出来）
                // 的 APN** 补写一次配置再激活，让「断开再拨」能正常来回。
                let last = self.last_dial_apn();
                if !last.is_empty() {
                    let pt = if pdp_type.is_empty() {
                        "IPV4V6"
                    } else {
                        &pdp_type
                    };
                    if self.set_apn(cid, pt, &last, false).is_ok() {
                        self.dial_step(
                            "补写 APN（该 cid 停用后会从配置列表里消失）",
                            true,
                            &format!("cid={cid} {pt} {last}"),
                        );
                        st_err = self.set_pdp(cid, true, req.reconnect).err();
                        st = self.params_refresh();
                    }
                }
            }
        }

        // ②b 私有数据通道指令（ECM/RNDIS/NCM）；QMI/MBIM 走不到这里。
        //     失败先记步骤，允许回退时再补一次 CGACT —— 老固件对私有指令回 ERROR
        //     很常见，直接判失败会让本来能用的机型彻底拨不出去。
        let mut vendor_ok = true;
        let mut vendor_err = String::new();
        for step in &plan.activate {
            // 每条私有激活指令前都看一眼代次：一条 GTRNDIS/QNETDEVCTL 就要几秒，
            // 用户在这期间点断开是常态，别让后面的指令把刚拆掉的承载又激活起来。
            self.dial_stale(epoch)?;
            let resp = self.at_cmd_prio(Prio::Data, &step.cmd);
            let ok = is_ok(&resp);
            self.dial_step(
                &format!("数据通道（{}）", step.cmd),
                ok,
                if ok {
                    step.why
                } else {
                    "模组拒绝该指令"
                },
            );
            if !ok {
                if step.optional {
                    continue;
                }
                vendor_ok = false;
                vendor_err = format!("模组拒绝 {}（{}）", step.cmd, step.why);
                break;
            }
        }
        if !vendor_ok && plan.cgact_fallback && !plan.pdp_first {
            self.dial_step(
                "私有指令被拒，回退 3GPP 激活",
                true,
                &format!("{vendor_err}；改发 AT+CGACT=1,{cid}"),
            );
            st_err = self.set_pdp(cid, true, req.reconnect).err();
            st = self.params_refresh();
            vendor_ok = st_err.is_none();
        }

        if let Some(e) = st_err {
            self.dial_step("激活 PDP（AT+CGACT）", false, &e.to_string());
            // 失败时补一次前置体检：把「SIM 未就绪 / 未在线 / 未注册」写进错误，
            // 否则界面上只看到一句「激活失败」，排障时完全无从下手。
            let rd = self.dial_readiness();
            let why = rd.reason();
            let detail = if why.is_empty() {
                e.to_string()
            } else {
                format!("{e}（{why}）")
            };
            self.dial_step("拨号前置体检", false, &detail);
            return Err(msg(self.dial_fail_guarded(epoch, &detail).last_error));
        }
        if !vendor_ok {
            let detail = format!("{vendor_err}；{}", plan.note);
            self.dial_step("拨号前置体检", false, &detail);
            return Err(msg(self.dial_fail_guarded(epoch, &detail).last_error));
        }
        // 私有指令激活后，上下文列表可能才更新（没走 CGACT，params 还停在旧值）
        if !plan.pdp_first && !plan.activate.is_empty() {
            st = self.params_refresh();
        }
        let mut apn_in_use = apn.to_string();
        let mut type_in_use = pdp_type.clone();
        if let Some(c) = st.contexts.iter().find(|c| c.cid == cid) {
            if !c.apn.is_empty() {
                apn_in_use = c.apn.clone();
            }
            if !c.pdp_type.is_empty() {
                type_in_use = c.pdp_type.clone();
            }
        }
        // AT 激活已经落地，但**先别宣布**：这中间用户可能点了断开 / 刚发起了新拨号。
        // 代次变了就停在这里 —— 状态由新意图的持有者决定，本次只把错误带回去。
        self.dial_stale(epoch)?;
        if plan.pdp_first {
            self.dial_step("激活 PDP（AT+CGACT）", true, &format!("cid={cid} 已激活"));
        } else {
            self.dial_step("数据通道已建立", true, plan.note);
        }
        self.dial_update(|s| {
            s.apn = apn_in_use;
            s.pdp_type = type_in_use;
        });

        // ②c 顺手把 IMS 上下文也激活（VoLTE / IMS 短信的前提）。
        // ⚠️ 失败只记一条步骤：有些固件就是不许手动激活 IMS，绝不能因此把拨号判成失败。
        if activate_ims {
            let res = self.activate_ims(&st.contexts);
            self.dial_step(
                "激活 IMS 上下文（AT+CGACT）",
                res.status != "fail",
                &res.note,
            );
        }

        // ③ 读本机地址（读不到不算致命：分配可能还在协商，页面可稍后刷新）
        match self.query_pdp_addrs(cid) {
            Ok((ipv4, ipv6)) => {
                self.dial_step(
                    "读取本机地址（AT+CGPADDR）",
                    true,
                    format!("{ipv4} {ipv6}").trim(),
                );
                self.dial_update(|s| {
                    s.ipv4 = ipv4;
                    s.ipv6 = ipv6;
                });
            }
            Err(e) => self.dial_step("读取本机地址（AT+CGPADDR）", false, &e.to_string()),
        }

        // ③b 模组侧数据面核对（鼎桥 MT5700：`AT^NDISSTATQRY?`）。
        //     只看 `AT+CGPADDR` 不够 —— 模组可能报了 PDP 地址却根本没把数据
        //     送进 USB 网卡。上游把这条与 `AT+CGACT?` 一起当「可用性双判决」。
        if let Some(cmd) = plan.autodial_probe.as_ref().and_then(|p| p.status) {
            let resp = self.at_cmd_prio(Prio::Data, cmd);
            let (ok, note) = match ndis_stat_active(&resp) {
                Some(true) => (true, "cid=1 数据面已连接"),
                Some(false) => (false, "模组报告 cid=1 未连接（自拨可能未生效）"),
                // 固件不支持/回 ERROR：不据此判失败，以主机网卡与路由为准
                None => (true, "应答无法解析（固件可能不支持该查询），以主机网卡为准"),
            };
            self.dial_step(&format!("模组数据面（{cmd}）"), ok, note);
        }

        // ④ 找主机侧网卡：**只认这个模组 USB 设备下的网卡**，绝不按名字猜。
        //
        //    早先走 `pick_dial_iface(&dial_iface_snapshot())` 的名字匹配，
        //    实机翻车：RNDIS 模组的数据口是 eth2（挂在模组 USB 接口上），
        //    而名字匹配把 SoC 有线口 eth1 认了进去 —— 页面「主机网卡接口 /
        //    已分配 IPv4」显示的是主路由 LAN 的 eth1 + 192.168.1.x，
        //    与模组毫无关系。数据口一定挂在模组自己的 USB 接口上，
        //    `usb_netifs_for_port` 按 sysfs 归属枚举，天然排除了板载口。
        let usb_names = usb_netifs_for_port(&self.port());
        let usb_pick = usb_names
            .iter()
            .find(|n| crate::netprov::provision::qmap_mode(n) == 1)
            .or_else(|| usb_names.first());
        if let Some(n) = usb_pick {
            let mut note = n.clone();
            // 少数机型（FM350 系列）模组侧 DHCP 很慢/不稳：可能要手工配一次网卡 IP
            if let Some(quirk) = host_nic_quirk(self.model_raw().unwrap_or_default().as_str()) {
                note += &format!("；⚠️ {quirk}");
            }
            let addrs = iface_addrs_cached(n);
            self.dial_step("主机侧网卡（模组 USB 设备下）", true, &note);
            self.dial_update(|s| {
                s.host_iface = n.clone();
                s.host_ips = addrs;
            });
        } else {
            self.dial_step(
                "主机侧网卡候选",
                false,
                "本机没找到像模组数据口的网卡（可能主机侧拨号器还没拉起来）",
            );
        }

        // ④b 链路校验：只凭「PDP 激活 + 模组给了地址」就宣布成功是骗人 ——
        //     主机网卡可能还没起来（FM350 实测：模组侧都好，eth2 挂 169.254、
        //     无默认路由）。这里把「网卡 / 路由」两层也查一遍，写进 steps；
        //     结论由 dial_status 的 phase 对外（state 契约不动）。
        let st_now = self.dial_status();
        let iface_up = !st_now.host_iface.trim().is_empty() && !st_now.host_ips.is_empty();
        if iface_up {
            let route_ok = crate::netprov::route::has_default_via(&st_now.host_iface);
            self.dial_step(
                "主机网卡就绪（有地址）",
                true,
                &format!("{} {}", st_now.host_iface, st_now.host_ips.join(" ")),
            );
            self.dial_step(
                "默认路由经该网口",
                route_ok,
                if route_ok {
                    ""
                } else {
                    "没有经它的默认路由：地址配了也出不去（查 netifd 配置 / metric）"
                },
            );
        } else {
            self.dial_step(
                "主机网卡就绪（有地址）",
                false,
                &if st_now.host_iface.trim().is_empty() {
                    "还没找到模组对应的数据网卡".to_string()
                } else {
                    format!("{} 还没拿到地址（DHCP 未回 / 静态未配）", st_now.host_iface)
                },
            );
        }

        // 最后一道门禁：只凭「PDP 激活 + 模组给了地址」宣布成功之前，再确认意图没被换掉。
        // 这一条挡的是「拨号进行中点断开」——旧流程醒来不能把状态改回 connected。
        self.dial_stale(epoch)?;
        self.dial_update(|s| {
            s.state = DIAL_CONNECTED.to_string();
            s.state_text = dial_state_text(DIAL_CONNECTED);
            s.connected_at = rfc3339(unix_now());
            s.last_error = String::new();
            s.backend = "at".to_string();
        });
        Ok(self.dial_status())
    }

    /// 断开数据连接。
    ///
    ///   QMI / MBIM → 拨号器由 handler 在调本函数**之前**就停掉（顺序要紧，
    ///                 见 `http/handlers/dial_disconnect.rs`），这里只重置状态；
    ///   其它        → 发 `AT+CGACT=0,<cid>` + 回读确认。
    ///
    /// cid <= 0 时用当前拨号状态里的 cid，再不行用数据默认 cid。
    /// ⚠️ 内部上下文（IMS / sos）有的固件不许手动停用，会回 ERROR —— 那时如实报错，
    /// 数据面状态保持不动，但会落 `manual_stop`，避免自动组网马上又拨回来。
    pub fn hangup(&self, cid: i32) -> Result<DialState> {
        // 「用户要断开」是最高优先级的意图：第一步就作废所有在途拨号流程
        // （它们醒来后会被 `dial_stale` 挡住，不会把状态改回 connected）。
        self.bump_dial_epoch();
        // 同时作废「人刚点的拨号」交办：断开之后再让协调器建会话就自相矛盾了。
        self.take_manual_dial_request();
        let mut cid = cid;
        if cid <= 0 {
            cid = self.dial_state.lock().unwrap().cid;
        }
        if cid <= 0 {
            cid = DEFAULT_DATA_CID;
        }
        if !valid_cid(cid) {
            // 已经 bump 了代次（在途拨号会被挡住），但如果只返回 Err、不留「人」的
            // 停止意图，协调器下一轮就会按退避把会话重新建起来 —— 用户看到的是
            // 「点了断开又自己连上」。所以这里同样落 manual_stop，状态其余字段
            // 保持现状（我们不知道模组当前实际处于什么状态）。
            let reason = format!("cid 必须在 0~42 之间，当前 {cid}");
            self.dial_update(|s| {
                s.last_error = reason.clone();
                s.manual_stop = true;
                s.stop_reason = "manual_stop".to_string();
            });
            return Err(msg(reason));
        }

        // QMI/MBIM：数据呼叫归主机侧拨号器，模组侧本来就没有我们激活的上下文。
        //
        // ⚠️ 这里必须是 `ensure_dial_kind()` 而不是 `cached_dial_kind()`：后者只在
        // 「拨过号 / 页面拉过 `/api/dial`」之后才有值。**从未拨号的** QMI 模组点
        // 「断开」时 kind 是空串，会掉进下面的 AT 分支去发 `AT+CGACT=0` ——
        // 模组侧上下文不是我们激活的，指令通常被拒 ⇒ `hangup` 直接返回 Err，
        // 状态**不置 idle、也不置 manual_stop**，协调器下一轮又把会话建回来，
        // 用户看到的是「点了断开，过一会儿自己又连上了」。
        let kind = self.ensure_dial_kind();
        if wan_host_dial_by_daemon(&kind) {
            self.dial_update(|s| {
                s.state = DIAL_IDLE.to_string();
                s.state_text = dial_state_text(DIAL_IDLE);
                s.cid = cid;
                s.ipv4 = String::new();
                s.ipv6 = String::new();
                s.host_iface = String::new();
                s.host_ips = Vec::new();
                s.connected_at = String::new();
                s.last_error = String::new();
                s.manual_stop = true; // 尊重「人」的断开
                s.stop_reason = "manual_stop".to_string(); // 门禁判据同口径：用户断开
                s.backend = String::new();
                s.steps = vec![DialStep {
                    name: "断开数据连接（停止主机侧拨号器）".into(),
                    ok: true,
                    // 拨号器由 handler 在调 hangup 之前就停掉了（顺序要紧，
                    // 见 handlers/dial_disconnect.rs）；这里只说结果
                    info: "已停止 modemd 托管的拨号器（连它拉起的 udhcpc 一起），并置 manual_stop；自动组网不会再把它拉回来".into(),
                    at: rfc3339(unix_now()),
                }];
            });
            return Ok(self.dial_status());
        }

        // ECM/RNDIS/NCM：断开必须和激活走**同一套配方**（见 `vendor::datacall`）。
        // 早先只会发 AT+CGACT=0：移远/华为/美格那几家根本不断开数据通道，
        // 网卡还在、模组还在往主机送包，页面上却显示「已断开」。
        let plan = self.data_channel_for(&kind, cid);
        let mut steps: Vec<datacall::AtStep> = plan.deactivate.clone();
        // 华为展锐自拨：先问模组「自拨开着吗」，再决定要不要 CFUN 循环。
        // 依据 QModem `auto_dial_hang_huawei_unisoc`（modem_dial.sh:1546-1568）：
        // 开着才 `=0` + CFUN 循环；没开过还去循环，会把一次「点断开」
        // 变成整模组重新注册（掉网几秒到几十秒），此时改走通用 NDISDUP。
        if let Some(probe) = &plan.autodial_probe {
            let resp = self.at_cmd_prio(Prio::Data, probe.query);
            // 回读形如 `^SETAUTODIAL: 1,4`（固件也可能印成 `^SETAUTODAIL:`），
            // 冒号后第一段是开关状态；查不到/回 ERROR 一律按「没开」处理。
            let autodial_on = autodial_is_on(&resp);
            self.dial_step(
                &format!("查询模组自拨状态（{}）", probe.query),
                true,
                if autodial_on {
                    "自拨开启中，按配方断开"
                } else {
                    "自拨未开启，跳过 CFUN 循环，改走通用断开"
                },
            );
            if !autodial_on {
                steps = vec![datacall::AtStep::new(
                    probe.fallback,
                    "自拨未开启时改发通用 NDISDUP 断开，不碰射频",
                )];
            }
        }
        if steps.is_empty() {
            if plan.cgact_fallback {
                steps.push(datacall::cgact_deactivate(cid));
            } else {
                // 模组自持会话（合宙）：上游明确「断开不动模组」，只停主机侧接口。
                self.dial_update(|s| {
                    s.state = DIAL_IDLE.to_string();
                    s.state_text = dial_state_text(DIAL_IDLE);
                    s.cid = cid;
                    s.ipv4 = String::new();
                    s.ipv6 = String::new();
                    s.host_iface = String::new();
                    s.host_ips = Vec::new();
                    s.connected_at = String::new();
                    s.last_error = String::new();
                    s.manual_stop = true; // 尊重「人」的断开
                    s.stop_reason = "manual_stop".to_string();
                    s.backend = String::new();
                    s.steps = vec![DialStep {
                        name: "断开数据连接（模组自持会话）".into(),
                        ok: true,
                        info: plan.note.to_string(),
                        at: rfc3339(unix_now()),
                    }];
                });
                return Ok(self.dial_status());
            }
        }

        let mut last_ok = String::new();
        for step in &steps {
            let resp = self.at_cmd_prio(Prio::Data, &step.cmd);
            if !is_ok(&resp) {
                let tail = format!("{}（{}）", step.cmd, step.why);
                self.dial_step(&format!("断开数据连接（{}）", step.cmd), false, &tail);
                // 断开被拒（内部上下文 IMS/sos 不允许手动停用；或该 cid 本来就没激活）
                // 时**不改数据面状态**——我们不知道它现在到底连没连。但「人点了断开」
                // 这个意图必须落下来：否则协调器按退避又把会话拨回来，页面看起来
                // 像「点了断开，过一会儿自己连上」。manual_stop 只影响自动组网，
                // 不会替模组去动内部上下文。
                let err = format!(
                    "模组拒绝 {}（内部上下文 IMS/sos 不允许手动停用；或该 cid 本来就没激活）",
                    step.cmd
                );
                self.dial_update(|s| {
                    s.last_error = err.clone();
                    s.manual_stop = true;
                    s.stop_reason = "manual_stop".to_string();
                });
                return Err(msg(err));
            }
            last_ok = step.cmd.clone();
        }
        // 回读确认（去激活通常很快，读不到也不影响「已经下发过」这件事，所以不当失败）
        let activated = self.at_cmd_prio(Prio::Data, "AT+CGACT?");
        // 三态判据：模组一条 `+CGACT:` 行都不回时（实测广和通 MTK 平台如此），
        // 旧写法会把「没列明细」误读成「已确认去激活」， diagnostically 是两件事。
        let mut note = String::new();
        match cgact_state(&activated, cid) {
            Some(true) => note = "回读仍显示激活（可能固件延迟）".to_string(),
            Some(false) => {}
            None => note = "模组未回读激活明细，去激活结果以已下发为准".to_string(),
        }
        self.dial_update(|s| {
            s.state = DIAL_IDLE.to_string();
            s.state_text = dial_state_text(DIAL_IDLE);
            s.cid = cid;
            s.ipv4 = String::new();
            s.ipv6 = String::new();
            s.host_iface = String::new();
            s.host_ips = Vec::new();
            s.connected_at = String::new();
            s.last_error = String::new();
            s.manual_stop = true; // 是「人」断的：自动组网不要再替他把链路上拉
            s.stop_reason = "manual_stop".to_string();
            s.backend = String::new();
            s.steps = vec![DialStep {
                name: format!("断开数据连接（{last_ok}）"),
                ok: true,
                info: note,
                at: rfc3339(unix_now()),
            }];
        });
        Ok(self.dial_status())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------- 链路阶段 ----------

    /// 自拨状态回读：冒号后可能带空格，固件还有 `SETAUTODAIL` 拼写。
    #[test]
    fn autodial_probe_parses_switch_after_colon() {
        assert!(autodial_is_on("^SETAUTODIAL: 1,4\r\nOK"));
        assert!(autodial_is_on("^SETAUTODAIL:1,4"));
        assert!(!autodial_is_on("^SETAUTODIAL: 0,4"));
        assert!(!autodial_is_on("ERROR"), "回 ERROR 按未开启处理");
        assert!(!autodial_is_on(""), "空应答按未开启处理");
        // 关键字出现在普通日志行里但没有冒号，不得误判
        assert!(!autodial_is_on("AT^SETAUTODIAL?"));
    }

    /// `^NDISSTATQRY` 首段是 cid：只有 `1,1` 才算已连接。
    #[test]
    fn ndis_stat_reads_cid_then_state() {
        assert_eq!(
            ndis_stat_active("^NDISSTATQRY: 1,1,,,\"IPV4\",0,,,\"IPV6\"\r\nOK"),
            Some(true)
        );
        // 未连接的回包 `1,0,...`：首段同样是 cid，不能读成「已连接」
        assert_eq!(ndis_stat_active("^NDISSTATQRY: 1,0,,,\"IPV4\""), Some(false));
        // 其它 cid 的活动不算主数据面
        assert_eq!(ndis_stat_active("^NDISSTATQRY: 3,1"), Some(false));
        // 不支持的固件 / 回 ERROR / 字段不足 → 无法判定
        assert_eq!(ndis_stat_active("ERROR"), None);
        assert_eq!(ndis_stat_active("^NDISSTATQRY: 1"), None);
        assert_eq!(ndis_stat_active("^NDISSTATQRY: x,1"), None);
    }

    #[test]
    fn phase_layers_follow_the_three_facts() {
        // ①②③ 全满足 → online
        assert_eq!(phase_for_connected(true, true, true), PHASE_ONLINE);
        // 模组侧都好、主机网卡也有地址，但默认路由走别的口 → route_pending
        assert_eq!(phase_for_connected(true, true, false), PHASE_ROUTE);
        // 网卡不在 / 没地址 → iface_pending（路由根本无从谈起）
        assert_eq!(phase_for_connected(true, false, false), PHASE_IFACE);
        assert_eq!(phase_for_connected(false, false, false), PHASE_IFACE);
        // 网卡不在但「有地址」在逻辑上不可能，这里只保证不 panic、给最保守值
        assert_eq!(phase_for_connected(false, true, true), PHASE_IFACE);
    }

    /// 清单形态核对：只有「清单里有这个型号、且形态对不上」才提示。
    #[test]
    fn shape_note_only_warns_on_real_mismatch() {
        let usb = vec!["rndis".to_string()];
        let pcie = vec!["mbim".to_string()];
        assert!(shape_note(&usb, &pcie, "rndis").is_none(), "一致不出声");
        assert!(
            shape_note(&usb, &pcie, "mbim").is_none(),
            "PCIe 形态也算一致"
        );
        assert!(
            shape_note(&usb, &pcie, "ECM").is_some(),
            "大小写无关，但仍要提示"
        );
        assert!(shape_note(&[], &[], "qmi").is_none(), "清单没登记就不猜");
        assert!(shape_note(&usb, &pcie, "").is_none(), "形态未知不提示");
        let note = shape_note(&usb, &pcie, "ecm").unwrap();
        assert!(note.contains("USB=rndis"), "{note}");
        assert!(note.contains("PCIe=mbim"), "{note}");
    }

    #[test]
    fn phase_text_is_human_readable() {
        assert_eq!(dial_phase_text(PHASE_ONLINE), "网络就绪（地址 + 默认路由）");
        assert_eq!(
            dial_phase_text(PHASE_IFACE),
            "数据会话已建立，主机网卡未就绪"
        );
        assert_eq!(dial_phase_text(PHASE_ROUTE), "网卡有地址，但默认路由不经它");
        // 未认识的值原样返回，不 panic
        assert_eq!(dial_phase_text("whatever"), "whatever");
    }

    // ---------- 拨号前置体检 ----------

    #[test]
    fn readiness_ok_when_all_three_pass() {
        let rd = DialReadiness {
            sim_ready: Some(true),
            cfun: Some(1),
            reg_state: Some(1),
            raw: Vec::new(),
        };
        assert!(rd.ok());
        assert_eq!(rd.reason(), "");
        // 漫游已注册（5）同样算就绪
        let roam = DialReadiness {
            reg_state: Some(5),
            ..rd
        };
        assert!(roam.ok());
        assert_eq!(roam.reason(), "");
    }

    #[test]
    fn readiness_reports_every_missing_precondition() {
        // 三项全缺（None = 问不出来）：两条「读不到」原因都要出现
        let rd = DialReadiness::default();
        assert!(!rd.ok());
        let why = rd.reason();
        assert!(why.contains("读不到 SIM 卡状态"), "{why}");
        assert!(why.contains("读不到注册状态"), "{why}");

        // SIM 明确未就绪（Some(false)）
        let pin = DialReadiness {
            sim_ready: Some(false),
            ..DialReadiness::default()
        };
        assert!(pin.reason().contains("SIM 卡未就绪"), "{}", pin.reason());

        // 飞行模式单独拦
        let fm = DialReadiness {
            sim_ready: Some(true),
            cfun: Some(4),
            reg_state: Some(1),
            raw: Vec::new(),
        };
        assert!(!fm.ok());
        assert!(fm.reason().contains("飞行模式"), "{}", fm.reason());

        // 未注册（既不是 1 也不是 5）
        let nr = DialReadiness {
            sim_ready: Some(true),
            cfun: Some(1),
            reg_state: Some(0),
            raw: Vec::new(),
        };
        assert!(!nr.ok());
        assert!(nr.reason().contains("未注册"), "{}", nr.reason());
    }

    // ---------- 状态机与校验 ----------

    #[test]
    fn cid_range() {
        assert!(valid_cid(0));
        assert!(valid_cid(1));
        assert!(valid_cid(42));
        assert!(!valid_cid(43));
        assert!(!valid_cid(-1));
    }

    #[test]
    fn pdp_type_enum() {
        assert!(valid_pdp_type("IP"));
        assert!(valid_pdp_type("ipv6"));
        assert!(valid_pdp_type(" IPV4V6 "));
        assert!(!valid_pdp_type("PPP"));
        assert!(!valid_pdp_type(""));
    }

    #[test]
    fn state_text_mapping() {
        assert_eq!(dial_state_text(DIAL_IDLE), "未拨号");
        assert_eq!(dial_state_text(DIAL_DIALING), "拨号中");
        assert_eq!(dial_state_text(DIAL_CONNECTED), "已连接");
        // 用户报的「拨号链路状态读不到」修复时统一了措辞：
        // failed 从「拨号失败」改成更准确的「连接异常」（链路已建立后掉线也算它）
        assert_eq!(dial_state_text(DIAL_FAILED), "连接异常");
        // 新增的三个状态：必须能和「未拨号」区分开，否则界面上看不出是哪种毛病
        assert_eq!(dial_state_text(DIAL_DISCONNECTED), "未连接");
        assert_eq!(dial_state_text(DIAL_DISCONNECTING), "正在断开");
        assert_eq!(dial_state_text(DIAL_UNKNOWN), "状态未知");
        assert_eq!(dial_state_text("别的"), "未拨号");
    }

    #[test]
    fn parse_iface_uptime_reads_number_and_rejects_zero() {
        assert_eq!(
            parse_iface_uptime(r#"{"up":true,"uptime":1388}"#),
            Some(1388)
        );
        assert_eq!(parse_iface_uptime(r#"{"up":true,"uptime":"42"}"#), Some(42));
        assert_eq!(parse_iface_uptime(r#"{"up":true,"uptime":0}"#), None);
        assert_eq!(parse_iface_uptime(r#"{"up":false}"#), None);
        assert_eq!(parse_iface_uptime("not json"), None);
    }

    #[test]
    fn iface_addr_parser_reads_inet_line() {
        // 解析 `ip -4 -o addr show` 的一行：别把 brd / scope 后面的东西当地址
        let line = "2: eth2    inet 10.42.0.16/24 brd 10.42.0.255 scope global eth2";
        let pos = line.find(" inet ").unwrap();
        let addr = line[pos + 6..].split_whitespace().next().unwrap();
        assert_eq!(addr, "10.42.0.16/24");
        // 没有 inet 的行（纯 link 信息）不该产出地址
        assert!(
            !"2: eth2    link/ether 00:00:11:12:13:14 brd ff:ff:ff:ff:ff:ff".contains(" inet ")
        );
    }

    #[test]
    fn zero_state_normalizes_to_idle() {
        let st = DialState::default().normalized();
        assert_eq!(st.state, DIAL_IDLE);
        assert_eq!(st.state_text, "未拨号");
    }

    // ---------- 类型表 ----------

    #[test]
    fn dial_types_table() {
        let t = dial_types();
        assert_eq!(t.len(), 5);
        assert_eq!(
            t.iter().map(|x| x.value.as_str()).collect::<Vec<_>>(),
            ["0", "1", "2", "3", "5"]
        );
        // 只有 MBIM 的模组侧 AT 拨号不够用
        assert!(!t.iter().find(|x| x.kind == "mbim").unwrap().at_dial);
        assert!(t.iter().filter(|x| x.at_dial).count() == 4);
    }

    #[test]
    fn kind_from_value_and_name() {
        assert_eq!(dial_kind_of("0"), "qmi");
        assert_eq!(dial_kind_of("5"), "ncm");
        assert_eq!(dial_kind_of("4"), "unknown");
        assert_eq!(dial_kind_of(""), "unknown");
        // ⚠️ rndis 必须先于 ndis 判定："RNDIS" 里就含 "ndis"
        assert_eq!(dial_kind_from_name("RNDIS"), "rndis");
        assert_eq!(dial_kind_from_name("QMI/NDIS"), "qmi");
        assert_eq!(dial_kind_from_name("mbim"), "mbim");
        assert_eq!(dial_kind_from_name("ECM"), "ecm");
        assert_eq!(dial_kind_from_name("NCM"), "ncm");
        assert_eq!(dial_kind_from_name("RMNET"), "");
        assert_eq!(dial_kind_from_name(""), "");
    }

    #[test]
    fn kind_lookup_and_label() {
        assert_eq!(dial_kind_label("qmi"), "QMI");
        assert_eq!(dial_kind_label("weird"), "weird");
        assert!(dial_type_by_value("1").is_some());
        assert!(dial_type_by_value("4").is_none());
        assert!(dial_type_by_kind("qmi").is_some());
        assert!(dial_type_by_kind("").is_none());
        assert!(dial_type_by_kind("unknown").is_none());
    }

    #[test]
    fn host_dial_dispatch() {
        assert!(wan_host_dial_by_daemon("qmi"));
        assert!(wan_host_dial_by_daemon("MBIM"));
        assert!(!wan_host_dial_by_daemon("ecm"));
        assert!(!wan_host_dial_by_daemon("ncm"));
        assert!(!wan_host_dial_by_daemon("rndis"));
        assert!(!wan_host_dial_by_daemon("unknown"));
    }

    #[test]
    fn usbnet_mode_names() {
        assert_eq!(usbnet_mode_name("0"), "QMI/NDIS");
        assert_eq!(usbnet_mode_name("1"), "ECM");
        assert_eq!(usbnet_mode_name("2"), "MBIM");
        assert_eq!(usbnet_mode_name("3"), "RNDIS");
        assert_eq!(usbnet_mode_name("5"), "NCM");
        assert_eq!(usbnet_mode_name("4"), "");
    }

    // ---------- 类码解析 ----------

    #[test]
    fn split_class_code_formats() {
        assert_eq!(
            split_usb_class_code("02/06/00"),
            ("02".into(), "06".into(), "00".into(), true)
        );
        assert_eq!(
            split_usb_class_code("02-0e-00"),
            ("02".into(), "0e".into(), "00".into(), true)
        );
        assert_eq!(
            split_usb_class_code("USB\\Class_02&SubClass_0e&Prot_00"),
            ("02".into(), "0e".into(), "00".into(), true)
        );
        // 只有类也能用（有些固件不填后两位）
        assert_eq!(
            split_usb_class_code("ff"),
            ("ff".into(), "".into(), "".into(), true)
        );
        // 一位十六进制补前导零
        assert_eq!(
            split_usb_class_code("2/6/0"),
            ("02".into(), "06".into(), "00".into(), true)
        );
        assert_eq!(
            split_usb_class_code("zz"),
            ("".into(), "".into(), "".into(), false)
        );
        assert_eq!(
            split_usb_class_code(""),
            ("".into(), "".into(), "".into(), false)
        );
    }

    #[test]
    fn classify_classes_priority() {
        // 控制口优先：02/0e → MBIM 即使同时存在 0a 数据口
        assert_eq!(
            classify_usb_classes(&["0a/00/00".into(), "02/0e/00".into()]),
            Some("2")
        );
        assert_eq!(classify_usb_classes(&["02/0d/00".into()]), Some("5"));
        assert_eq!(classify_usb_classes(&["ef/04/01".into()]), Some("3"));
        assert_eq!(
            classify_usb_classes(&["0a/00/00".into(), "02/06/00".into()]),
            Some("1")
        );
        // ⚠️ 单独一个 CDC Data（0a）**定不了类型**：ECM/NCM/MBIM 里都有它。
        // 实测 FM350-GL 就带 `0a/00/00`，老规则会把它判成 NCM（实际是 RNDIS）。
        assert_eq!(classify_usb_classes(&["0a/00/00".into()]), None);
        // FM350-GL 的真实接口组合：ACM + Data + 厂商私有 RNDIS
        // 没有标准数据类 ⇒ 描述符这一层认不出，交给主机侧驱动/机型兜底
        assert_eq!(
            classify_usb_classes(&[
                "02/02/ff".into(),
                "0a/00/00".into(),
                "ff/00/00".into(),
                "ff/42/01".into(),
            ]),
            None
        );
        // 只有厂商自定义接口 → 认不出
        assert_eq!(classify_usb_classes(&["ff/ff/ff".into()]), None);
    }

    #[test]
    fn rndis_driver_wins_over_cdc_data_class() {
        // 实机 FM350-GL：描述符只有 0a/00/00（无标准 RNDIS 类码），
        // 但主机侧驱动是 rndis_host ⇒ 判定依据应该落在驱动上，值必须是 3。
        assert_eq!(usbnet_from_host_driver("rndis_host"), "3");
        assert_eq!(usbnet_mode_name("3"), "RNDIS");
        // 常见驱动的映射不能变（ECM/NCM/QMI/MBIM）
        assert_eq!(usbnet_from_host_driver("cdc_ether"), "1");
        assert_eq!(usbnet_from_host_driver("cdc_ncm"), "5");
        assert_eq!(usbnet_from_host_driver("qmi_wwan"), "0");
        assert_eq!(usbnet_from_host_driver("cdc_mbim"), "2");
    }

    #[test]
    fn vendor_interface_detection() {
        assert!(has_vendor_interface(&[
            "02/02/01".into(),
            "ff/00/00".into()
        ]));
        assert!(!has_vendor_interface(&[
            "02/06/00".into(),
            "0a/00/00".into()
        ]));
    }

    #[test]
    fn class_summary_labels() {
        assert_eq!(class_summary("02/0d/00"), "02/0d/00 CDC-NCM 控制接口");
        assert_eq!(class_summary("02/06/00"), "02/06/00 CDC-ECM 控制接口");
        assert_eq!(
            class_summary("0a/00/00"),
            "0a/00/00 CDC 数据接口（ECM / NCM / MBIM 共用）"
        );
        assert_eq!(class_summary("ef/04/01"), "ef/04/01 RNDIS");
        // 认不出的原样回传，不猜
        assert_eq!(class_summary("99/99/99"), "99/99/99");
        let list = class_summary_list(&["02/06/00".into(), "02/06/00".into(), "0a/00/00".into()]);
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn reduce_codes_drops_shorthand() {
        // "02" 是 "02/06" 的简写（同一类里别人更具体）→ 去掉
        let out = reduce_usb_codes(&["02".into(), "02/06".into(), "0a".into()]);
        assert_eq!(out, vec!["02/06".to_string(), "0a".to_string()]);
        // 去重 + 排序
        let out = reduce_usb_codes(&["0a/00/00".into(), "02/0e/00".into(), "0a/00/00".into()]);
        assert_eq!(out, vec!["02/0e/00".to_string(), "0a/00/00".to_string()]);
    }

    // ---------- 主机侧网卡匹配 ----------

    #[test]
    fn iface_matching() {
        assert_eq!(match_dial_iface("wwan0"), (true, true));
        assert_eq!(match_dial_iface("usb0"), (true, true));
        assert_eq!(match_dial_iface("rmnet_data0"), (true, true));
        assert_eq!(match_dial_iface("eth0"), (true, false));
        assert_eq!(match_dial_iface("以太网"), (true, false));
        assert_eq!(match_dial_iface("docker0"), (false, false));
        assert_eq!(match_dial_iface("br-lan"), (false, false));
        assert_eq!(match_dial_iface("wlan0"), (false, false));
        assert_eq!(match_dial_iface("phy0-ap0"), (false, false));
        assert_eq!(match_dial_iface(""), (false, false));
    }

    #[test]
    fn pick_iface_ranking() {
        let list = vec![
            IfaceInfo {
                name: "eth0".into(),
                up: true,
                strong: false,
                addr: vec![],
            },
            IfaceInfo {
                name: "wwan0".into(),
                up: false,
                strong: true,
                addr: vec![],
            },
            IfaceInfo {
                name: "usb0".into(),
                up: true,
                strong: true,
                addr: vec![],
            },
        ];
        let best = pick_dial_iface(&list).unwrap();
        assert_eq!(best.name, "usb0");
        assert!(pick_dial_iface(&[]).is_none());
    }

    #[test]
    fn host_driver_to_usbnet() {
        assert_eq!(usbnet_from_host_driver("qmi_wwan"), "0");
        assert_eq!(usbnet_from_host_driver("cdc_mbim"), "2");
        assert_eq!(usbnet_from_host_driver("cdc_ether"), "1");
        assert_eq!(usbnet_from_host_driver("rndis_host"), "3");
        assert_eq!(usbnet_from_host_driver("cdc_ncm"), "5");
        // 定制固件的后缀变体
        assert_eq!(usbnet_from_host_driver("qmi_wwan_q"), "0");
        assert_eq!(usbnet_from_host_driver("cdc_mbim_qcom"), "2");
        // 认不出就不猜
        assert_eq!(usbnet_from_host_driver("e1000e"), "");
        assert_eq!(usbnet_from_host_driver(""), "");
    }

    // ---------- CGPADDR 解析 ----------

    #[test]
    fn looks_like_ip_cases() {
        assert!(looks_like_ip("10.42.1.67"));
        assert!(looks_like_ip("255.255.255.255"));
        assert!(!looks_like_ip("0.0.0.0"), "全零 = 未分配");
        assert!(!looks_like_ip("10.0.0"), "段数不够");
        assert!(!looks_like_ip("10.0.0.256"), "超范围");
        assert!(!looks_like_ip("a.b.c.d"));
    }

    #[test]
    fn split_addrs_standard_two_fields() {
        // 标准写法：两个引号字段
        let (v4, v6) = split_addrs("\"10.42.1.67\",\"2001:db8:1:2::8\"");
        assert_eq!(v4, "10.42.1.67");
        assert_eq!(v6, "2001:db8:1:2::8");
    }

    #[test]
    fn split_addrs_sixteen_decimal_bytes() {
        // 移远某些固件的怪写法：16 个十进制字节 = IPv6
        // 36=0x24 14=0x0e 4=0x04 0=0x00 | 88=0x58 40=0x28 24=0x18 86=0x56 |
        // 29=0x1d 217=0xd9 193=0xc1 130=0x82 | 175=0xaf 200=0xc8 182=0xb6 58=0x3a
        let (v4, v6) = split_addrs("32.1.13.184.0.1.0.2.0.0.0.0.0.0.0.8");
        assert_eq!(v4, "");
        assert_eq!(v6, "2001:db8:1:2::8");
    }

    #[test]
    fn split_addrs_rejects_zero_prefix() {
        // FM350-GL：只报接口标识（前 8 字节全 0）→ 不显示不可信的地址
        let (v4, v6) =
            split_addrs("\"10.42.2.236\",\"0.0.0.0.0.0.0.0.24.217.217.24.12.29.50.199\"");
        assert_eq!(v4, "10.42.2.236");
        assert_eq!(v6, "");
    }

    #[test]
    fn split_addrs_ipv6_only() {
        let (v4, v6) = split_addrs("\"2001:db8:1:2::8\"");
        assert_eq!(v4, "");
        assert_eq!(v6, "2001:db8:1:2::8");
    }

    #[test]
    fn parse_cgpaddr_prefers_cid() {
        let resp = "+CGPADDR: 1,\"10.0.0.1\",\"2001:db8:1:2:3:4:5:6\"\r\n\
                    +CGPADDR: 2,\"10.0.0.2\"\r\nOK\r\n";
        assert_eq!(
            parse_cgpaddr(resp, 1),
            ("10.0.0.1".into(), "2001:db8:1:2:3:4:5:6".into())
        );
        assert_eq!(parse_cgpaddr(resp, 2), ("10.0.0.2".into(), "".into()));
        // 偏好 cid 不在列表里 → 取第一个非空
        assert_eq!(
            parse_cgpaddr(resp, 9),
            ("10.0.0.1".into(), "2001:db8:1:2:3:4:5:6".into())
        );
        // 什么都没报
        assert_eq!(
            parse_cgpaddr("+CGPADDR: 1,\"0.0.0.0\"\r\nOK\r\n", 1),
            ("".into(), "".into())
        );
        assert_eq!(parse_cgpaddr("OK\r\n", 1), ("".into(), "".into()));
    }

    #[test]
    fn split_addrs_rejects_malformed_colon_form() {
        // 结构不合格的冒号写法必须拦下，不能原样写进接口配置
        assert_eq!(split_addrs("\"gg::1\""), ("".into(), "".into()));
        assert_eq!(split_addrs("\"2001::8::1\""), ("".into(), "".into())); // 两个 ::
        assert_eq!(
            split_addrs("\"2001:1:2:3:4:5:6:7:8\""),
            ("".into(), "".into())
        ); // 9 组
           // 占位地址
        assert_eq!(split_addrs("\"::\""), ("".into(), "".into()));
        assert_eq!(split_addrs("\"::1\""), ("".into(), "".into()));
        // zone id 与方括号展示形态
        assert_eq!(
            split_addrs("\"fe80::1%eth2\""),
            ("".into(), "fe80::1".into())
        );
        assert_eq!(
            split_addrs("\"[2001:db8::8]\""),
            ("".into(), "2001:db8::8".into())
        );
        // 内嵌 IPv4 仍合法
        assert_eq!(
            split_addrs("\"::ffff:10.0.0.1\""),
            ("".into(), "::ffff:10.0.0.1".into())
        );
    }

    #[test]
    fn split_addrs_rejects_dotted_placeholder() {
        // 广和通 MTK 平台 IPv6 未分配时回 16 段点分的 ::1 占位
        assert_eq!(
            split_addrs("\"10.42.4.240\",\"0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.1\""),
            ("10.42.4.240".into(), "".into())
        );
        // 实机真实地址（有前缀）照常解出
        assert_eq!(
            split_addrs("\"32.1.13.184.0.1.0.2.0.0.0.0.0.0.0.8\""),
            ("".into(), "2001:db8:1:2::8".into())
        );
    }

    // ---------- IMS 上下文 ----------

    #[test]
    fn ims_apn_detection() {
        assert!(ims_apn_name("ims"));
        assert!(ims_apn_name("IMS"));
        assert!(ims_apn_name("ims.apn"));
        assert!(ims_apn_name("ims-xxx"));
        assert!(!ims_apn_name("imsfoo"), "ims 后面紧跟字母数字的不算");
        assert!(!ims_apn_name("3gnet"));
        assert!(!ims_apn_name(""));
    }

    #[test]
    fn ims_context_selection() {
        let ctx = |cid: i32, apn: &str, internal: bool| Context {
            cid,
            pdp_type: "IP".into(),
            apn: apn.into(),
            active: false,
            internal,
        };
        // ① APN 就是 ims；② cid==1 且空 APN 且内部；别的空 APN 上下文不算
        let list = vec![
            ctx(1, "", true),
            ctx(2, "3GNET", false),
            ctx(3, "", false),
            ctx(5, "ims", false),
            ctx(5, "ims", false), // 去重
        ];
        assert_eq!(ims_context_cids(&list), vec![1, 5]);
        assert!(ims_context_cids(&[ctx(2, "3GNET", false), ctx(3, "", false)]).is_empty());
    }

    // ---------- 拨号请求 ----------

    #[test]
    fn dial_request_defaults() {
        let r = DialRequest::default();
        assert_eq!(r.cid, 0);
        assert!(r.apn.is_empty());
        assert!(!r.reconnect);
        assert!(!r.force);
    }

    // ---------- 拨号器托管：链路类型兜底（ensure_dial_kind） ----------

    #[test]
    fn ensure_dial_kind_answers_from_cache_without_probing() {
        // 拨号状态里已有类型（拨过号 / 页面拉过 / 上一轮探到过）⇒ 直接答，
        // 不再探测。cached 非空这条路必须保持零开销。
        let m = Modem::new(
            0,
            "ttyUSB0".into(),
            115_200,
            Duration::from_secs(1),
            crate::modem::vendor::Vendor::Quectel,
        );
        m.dial_update(|s| s.kind = "qmi".into());
        assert_eq!(m.ensure_dial_kind(), "qmi");
        assert_eq!(m.cached_dial_kind(), "qmi");
    }

    #[test]
    fn ensure_dial_kind_empty_when_nothing_can_be_probed() {
        // 没有 AT 口、sysfs 里也没有这个「端口」名对应的网卡 ⇒ 探不到 ⇒ 空串。
        // 调用方（拨号器托管）按「不接管」处理；这条同时钉住「探不到不猜」。
        let m = Modem::new(
            1,
            "definitely-not-a-real-port".into(),
            115_200,
            Duration::from_secs(1),
            crate::modem::vendor::Vendor::Unknown,
        );
        assert_eq!(m.ensure_dial_kind(), "");
        assert_eq!(m.cached_dial_kind(), "", "探不到就不回写，状态干净");
    }

    // ---------- 连接代次（统一生命周期） ----------

    fn dev_modem() -> Modem {
        Modem::new(
            0,
            "definitely-not-a-real-port".into(),
            115_200,
            Duration::from_secs(1),
            crate::modem::vendor::Vendor::Quectel,
        )
    }

    #[test]
    fn hangup_bumps_epoch_even_when_the_at_command_fails() {
        // 「用户断开」必须**先**作废在途拨号，再去发 AT。
        // 即使模组拒绝（IMS 内部上下文 / 端口不可用），代次也已经变了 ——
        // 在途拨号醒来后不会把状态改回 connected。
        let m = dev_modem();
        let before = m.dial_epoch();
        let _ = m.hangup(1); // 端口不存在 ⇒ 必失败，但 bump 已经发生
        assert!(m.dial_epoch() > before);
        // 失败也必须落「人」的停止意图：否则协调器按退避又拨回来
        let st = m.dial_status();
        assert!(st.manual_stop, "AT 断开失败也要置 manual_stop");
        assert_eq!(st.stop_reason, "manual_stop");
        assert!(!st.last_error.is_empty(), "错误要留给页面看");
    }

    #[test]
    fn iface_addr_parser_reads_both_families_and_drops_link_local() {
        let text = "\
2: eth2    inet 10.42.0.16/24 brd 10.42.0.255 scope global eth2\n\
2: eth2    inet6 2408:8207:1234::1/64 scope global dynamic mngtmpaddr\n\
2: eth2    inet6 fe80::1/64 scope link\n\
2: eth2    inet6 febf::2/64 scope global\n\
3: wwan0    inet6 2001:db8::5/64 scope global\n";
        assert_eq!(
            parse_iface_addrs(text),
            vec![
                "10.42.0.16/24".to_string(),
                "2408:8207:1234::1/64".to_string(),
                "2001:db8::5/64".to_string(),
            ],
            "双族都要读到，fe80::/10 链路本地一律丢弃"
        );
        // 没有地址 / 空输出
        assert!(parse_iface_addrs("2: eth2    inet6 fe80::1/64 scope link\n").is_empty());
        assert!(parse_iface_addrs("").is_empty());
    }

    #[test]
    fn restored_manual_stop_blocks_auto_dial() {
        // 重启后从盘上恢复「用户断开」：状态应为 idle、manual_stop=true，
        // 且 auto_connect_allowed 必须拒绝自动拨号（B-P2-8）。
        let m = dev_modem();
        m.restore_manual_stop("");
        let st = m.dial_status();
        assert!(st.manual_stop);
        assert_eq!(st.stop_reason, "manual_stop");
        assert_eq!(st.state, DIAL_IDLE);
        assert!(
            !crate::runtime::dialer::auto_connect_allowed(&st, true, true, false, true),
            "恢复的断开意图必须挡住自动拨号"
        );
        // 用户点「拨号」后应解除（恢复只是启动时的门禁，不是永久锁）
        let req = crate::modem::model::DialRequest::default();
        let _ = m.dial(&req, true, false);
        assert!(!m.dial_status().manual_stop);
    }

    #[test]
    fn manual_dial_request_is_one_shot_and_cleared_by_hangup() {
        let m = dev_modem();
        assert!(!m.manual_dial_requested());
        m.manual_dial_req
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(m.manual_dial_requested());
        assert!(m.take_manual_dial_request());
        assert!(!m.manual_dial_requested(), "交办是一次性的");
        m.manual_dial_req
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = m.hangup(1);
        assert!(!m.manual_dial_requested(), "断开要作废点过的拨号");
    }

    #[test]
    fn failed_dial_releases_busy_flag() {
        // 端口不存在 ⇒ 拨号在早期就失败；busy 必须随 RAII 放掉，
        // 否则第二次拨号会一直报「上一次拨号还在进行中」（B-P2-4）。
        let m = dev_modem();
        let req = crate::modem::model::DialRequest::default();
        assert!(m.dial(&req, true, false).is_err());
        assert!(!m.dial_in_progress(), "失败后 busy 必须已释放");
        // 第二次仍应进入拨号流程（失败原因还是端口，而不是 busy）
        let err = m.dial(&req, true, false).unwrap_err().to_string();
        assert!(
            !err.contains("还在进行中"),
            "第二次不该被 busy 拦住：{err}"
        );
    }

    #[test]
    fn hangup_with_invalid_cid_still_records_manual_stop() {
        // cid 越界是调用方 bug，但意图仍是「断开」——不能因为参数错就丢掉它，
        // 否则自动组网会把链路拉回来。
        let m = dev_modem();
        assert!(m.hangup(99).is_err());
        let st = m.dial_status();
        assert!(st.manual_stop);
        assert_eq!(st.stop_reason, "manual_stop");
        assert!(!st.last_error.is_empty());
    }

    // ---------- 主机侧拨号的承载独占（移植自上游 modemUsesHostDialer 闸门） ----------

    #[test]
    fn pdp_activation_is_blocked_for_host_dial_kinds() {
        // QMI/MBIM：数据承载归内置原生拨号器独占。模组侧**激活**必须被闸门拒掉
        // （上游 apiSetPDPActive 同款）—— 一激活，拨号器的 Start 就被模组拒
        //（QMUXError 0xe），页面上原生拨号器就一直「未运行」。
        let m = dev_modem();
        m.dial_update(|s| s.kind = "qmi".into());
        let err = m.set_pdp(1, true, false).unwrap_err().to_string();
        assert!(err.contains("主机侧拨号"), "激活必须被闸门拦下：{err}");
        let err = m.set_pdp(1, true, true).unwrap_err().to_string();
        assert!(err.contains("主机侧拨号"), "重连也按激活拦：{err}");
        // 停用（放掉承载）必须放行 —— 走到 AT 那步才失败（端口不存在），
        // 错误信息是「停用失败」而不是闸门文案。
        let err = m.set_pdp(1, false, false).unwrap_err().to_string();
        assert!(
            !err.contains("主机侧拨号") && err.contains("停用"),
            "停用不该被闸门拦：{err}"
        );
        // 非主机侧类型（ECM 等）不受闸门影响：走 AT、报 AT 层的错误
        let m = dev_modem();
        m.dial_update(|s| s.kind = "ecm".into());
        let err = m.set_pdp(1, true, false).unwrap_err().to_string();
        assert!(!err.contains("主机侧拨号"), "ECM 不该被闸门拦：{err}");
    }

    #[test]
    fn release_host_dial_contexts_is_a_noop_when_nothing_is_active() {
        // 回读不到激活上下文、本进程也没拨过号（cid=0）⇒ 没有要释放的。
        // 端口不存在 ⇒ 回读必然失败 ⇒ 走的就是这条空路径。
        let m = dev_modem();
        assert!(m.release_host_dial_contexts().is_none());
    }

    #[test]
    fn native_up_is_rejected_after_an_intent_change() {
        let m = dev_modem();
        let epoch = m.dial_epoch();
        // 代次已过期（模拟：建会话期间用户点了断开）
        let _ = m.hangup(1);
        assert!(
            !m.note_native_up(epoch, "native-qmi", "stale"),
            "过期代次不能写 connected"
        );
        assert_ne!(m.dial_state.lock().unwrap().state, DIAL_CONNECTED);
    }

    #[test]
    fn native_up_and_down_keep_the_authoritative_state() {
        let m = dev_modem();
        let epoch = m.dial_epoch();
        assert!(m.note_native_up(epoch, "native-mbim", "plan"));
        {
            let st = m.dial_state.lock().unwrap();
            assert_eq!(st.state, DIAL_CONNECTED);
            assert_eq!(st.backend, "native-mbim");
            assert!(!st.manual_stop, "后端在跑会话 ≠ 用户断开");
        }
        // 掉线：回到 dialing（准备重拨），但**不能**置 manual_stop，
        // 否则统一调度会把它当成用户断开、再也不重拨。
        assert!(m.note_native_down(epoch, "packet service status != connected"));
        {
            let st = m.dial_state.lock().unwrap();
            assert_eq!(st.state, DIAL_DIALING);
            assert!(!st.manual_stop);
            assert!(st.last_error.contains("packet service"));
        }
    }

    #[test]
    fn external_break_invalidates_in_flight_dial() {
        // 重启 / 飞行模式 / 切网卡：作废在途流程，状态拉回 dialing，
        // 由统一调度按退避重拨（而不是永远停在 connected）。
        let m = dev_modem();
        m.dial_update(|s| {
            s.state = DIAL_CONNECTED.into();
            s.backend = "at".into();
        });
        let before = m.dial_epoch();
        m.note_external_break("模组重启中");
        assert!(m.dial_epoch() > before);
        let st = m.dial_state.lock().unwrap();
        assert_eq!(st.state, DIAL_DIALING);
        assert!(!st.manual_stop);
    }
}
