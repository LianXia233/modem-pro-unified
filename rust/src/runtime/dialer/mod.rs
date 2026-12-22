//! 拨号协调器：全仓**唯一**的连接决策与生命周期调度点。
//!
//! ## 它解决什么问题（重构前）
//!
//! 早先「要不要连、谁来连、失败了怎么重试」散在三处，各判各的：
//!
//! | 决策点 | 节拍 | 退避 | 覆盖范围 |
//! | --- | --- | --- | --- |
//! | `loops::spawn_auto_dial` | 30s | 固定 300s | 仅 AT 路径（ECM/RNDIS/NCM） |
//! | `DialerSupervisor::reconcile` | 15s | 5→60s 指数 | 仅 QMI/MBIM |
//! | `handlers::dial_connect` | 按请求 | 无 | 手动（两条路径都碰） |
//!
//! 三者对 `dial_enabled` / `manual_stop` 的判定各写一遍，状态也各存一份：
//! `DialState` 只被 AT 路径写过，QMI/MBIM 会话建好之后**没有任何人**把状态
//! 改成 `connected`（页面永远停在「拨号中」）；重拨失败各自退避，互不知情。
//!
//! ## 现在
//!
//! 本模块是**唯一**做「该不该连 / 该重试吗 / 该停吗」的地方，其它入口只提交意图：
//!
//! ```text
//! 手动 /api/dial/connect ──┐
//! 异步任务 dial.connect  ──┼─→ Modem::dial()（AT 后端，同步执行）
//! 自动调度（本模块 tick）──┘        └─ 代次门禁，成功后写 DialState
//!
//! 自动调度（本模块 tick）────→ native::Session::start()（QMI/MBIM 后端）
//!                                  └─ 成功后回调 Modem::note_native_up()
//!
//! /api/dial/disconnect ────→ stop_modem() + Modem::hangup()（bump 代次）
//! ```
//!
//! 统一规则：
//! - **一个模组同一时刻只有一个有效连接意图**（`Modem::dial_epoch` 代次）；
//! - **一套退避策略**（[`Backend`] 区分初始值/上限，见 [`retry_delay`]）；
//! - **一套状态写入点**：AT 后端在 `dial_inner`，原生后端在 `note_native_up/down`，
//!   断开在 `hangup`；本模块不直接改 `DialState`，只调用这些入口。
//!
//! ## 分层
//!
//! | 文件 | 职责 | 单测 |
//! | --- | --- | --- |
//! | `mod.rs`（本文件） | 编排：该不该跑、掉线重拨、失败退避、按模组回收 | 全部可 |
//! | `native/mod.rs` | 计划：控制口反查、QMAP 参数、链路分派 | 纯函数可测 |
//! | `native/qmi_link.rs` | QMI 传输 + WDS 数据呼叫 + QMAP 绑 mux | 需真设备 |
//! | `native/mbim_link.rs` | MBIM 传输 + Basic Connect | 需真设备 |
//! | `qmi.rs` / `mbim.rs` | 线协议编解码（golden bytes） | 全部可 |
//!
//! ## 权威语义（`files/etc/modemd/config.toml` §`[net]`）
//!
//! - 每轮组网循环（15s，`provision::run_once`）调一次 [`DialerSupervisor::reconcile`]；
//! - 模组拔了 / 手动断开 → 停掉；掉线 → 重拨；失败 → 按 [`retry_delay`] 退避；
//! - 地址/DNS/默认路由仍由 netifd 的 `proto=modem_pro`（udhcpc + odhcp6c）取，
//!   与外部拨号器时代完全一样 —— 切后端不改变接口形态；
//! - 控制口按 sysfs 反查（`cdc-wdm` / `GobiQMI` / `mhi_QMI`），**不猜**
//!   `/dev/cdc-wdm0`：多模组时会把呼叫建到别人身上；
//! - QMAP 模组（`qmap_mode > 0`）先发 `WDA Set Data Format`，再把 v4/v6
//!   两个 WDS client 绑到同一个 mux（`0x81` = PDN 1）。
//!
//! ## 与旧实现的关系
//!
//! 2026-10-19 起四家厂商的 C 拨号器（quectel-CM / fibocom-dial / meig-cm /
//! simcom-cm）已从本仓库移除，`host_dial_bin` 只剩「内置」一种取值；
//! 旧配置里写外部二进制名的行为是**忽略并告警**，不会静默退回别的实现。
//!
//! 2026-10-21 起 `http::loops::spawn_auto_dial` 并入本模块的 `reconcile`：
//! AT 路径的自动重拨与 QMI/MBIM 的托管共用同一个节拍、同一套意图判定与退避表。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::http::AppState;
use crate::modem::model::dial::{DIAL_CONNECTED, DIAL_DIALING};
#[cfg(unix)]
use crate::modem::model::is_internal_apn;
#[cfg(unix)]
use crate::modem::model::Modem;
#[cfg(unix)]
use crate::netprov::provision::device_for;

#[cfg(unix)]
pub mod native;

/// 拨号门禁（跨平台纯逻辑：配置归一化也用它，见 `config::net::normalize`）。
pub mod gate;

#[cfg(unix)]
mod mbim;
#[cfg(unix)]
mod qmi;

/// 全局托管器（`lib.rs` 的退出钩子与组网循环共用同一个）。
static SUPERVISOR: OnceLock<DialerSupervisor> = OnceLock::new();

/// 全局托管器（进程内单例）。
pub(crate) fn supervisor() -> &'static DialerSupervisor {
    SUPERVISOR.get_or_init(DialerSupervisor::new)
}

/// 停止所有会话（进程退出时调）。
pub fn cleanup_all() {
    supervisor().stop_all();
}

/// 后端类型（只影响**重试节奏**，不影响连接操作本身）。
///
/// 为什么两种节奏：AT 路径的失败绝大多数是**持续性前置条件**（没插卡 / 无服务 /
/// 套餐欠费），快速重试只是白刷串口与射频；原生会话的失败更多是**瞬时性**的
/// （控制口刚出现、QMI 事务超时、网卡还没被 netifd 拉起来），值得快速重来。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// 模组侧 AT 配方（ECM / RNDIS / NCM / unknown）。
    At,
    /// 主机侧内置拨号器（QMI / MBIM）。
    Native,
}

/// 「本协调器已派出一轮 AT 拨号」的 RAII 标记。
///
/// 用 Drop 而不是手写删除：工作线程即使中途 panic，标记也会被清掉，
/// 不会让这台模组从此再也等不到自动重拨。
#[cfg(unix)]
struct InFlight(u32);

#[cfg(unix)]
impl Drop for InFlight {
    fn drop(&mut self) {
        supervisor().in_flight.lock().unwrap().remove(&self.0);
    }
}

/// 第 `fails` 次连续失败后的重试间隔（统一策略，两种后端只差参数）。
///
/// | 后端 | 序列 | 理由 |
/// | --- | --- | --- |
/// | AT | 30 / 60 / 120 / 300s | 失败多为持续前置条件（无卡/无服务），重试太密会反复触发射频激活 |
/// | Native | 5 / 10 / 20 / 40 / 60s | 失败多为瞬时（控制口/网卡尚未就绪），快速重来能显著缩短恢复时间 |
pub fn retry_delay(backend: Backend, fails: u32) -> Duration {
    let f = fails.max(1);
    match backend {
        Backend::Native => {
            let secs = 5u64.saturating_mul(1 << (f - 1).min(4));
            Duration::from_secs(secs.min(60))
        }
        Backend::At => {
            // 30 → 60 → 120 → 240 → 300（封顶）
            let secs = 30u64.saturating_mul(1 << (f - 1).min(4)).min(300);
            Duration::from_secs(secs)
        }
    }
}

/// 每个模组的重试台账（一种后端运行时只会用到其中一种节奏）。
#[derive(Debug, Default, Clone)]
struct Retry {
    /// 上次失败时刻；`None` = 还没失败过（未退避）。
    last: Option<Instant>,
    /// 连续失败次数（成功即清零并删除条目）。
    fails: u32,
    /// 上次失败原因（用于「错误变了就立刻重试」）。
    reason: String,
}

/// 掉线自愈的计数（一台模组一份）。
///
/// 「会话在跑但数据网卡一直没有地址」时的重开记账 —— 移植自上游
/// `hostDialRestartState`：会话跑满 [`HEAL_AFTER`] 还没地址就重开、
/// 两次之间至少隔 [`HEAL_GAP`]、连开 [`HEAL_MAX`] 次后就只在日志里提醒；
/// 拿到地址（或模组没了 / 用户停掉）⇒ 清零。
#[cfg(unix)]
#[derive(Debug, Default)]
struct Heal {
    last: Option<Instant>,
    count: u32,
}

/// 会话跑了这么久还没地址才算「卡住」（含刚拨号的时间，上游 60s 同值）。
#[cfg(unix)]
const HEAL_AFTER: Duration = Duration::from_secs(60);
/// 两次自愈重开之间至少隔这么久（上游 120s 同值）。
#[cfg(unix)]
const HEAL_GAP: Duration = Duration::from_secs(120);
/// 连续自愈这么多次还没好就不再重开（链路真坏了不能无限打转，上游 10 次同值）。
#[cfg(unix)]
const HEAL_MAX: u32 = 10;

/// 自愈复位：连续失败到这个次数才重启模组（上游 `reset_before_dial` 阈值 5 同值）。
#[cfg(unix)]
const RESET_AFTER_FAILS: u32 = 5;
/// 复位后等 AT 口恢复的上限（上游 150s 同值，见 [`Modem::wait_at_ready`]）。
#[cfg(unix)]
const RESET_WAIT_AT: Duration = Duration::from_secs(150);

/// 自愈复位的台账（一台模组一份）。
///
/// 与 [`RetryTable`] 分开记：退避表是两种后端**共用**的节奏，而复位只服务
/// 原生后端 —— AT 路径的持续失败（没插卡 / 无服务 / 欠费）不该触发模组重启。
/// 记法与退避表一致：错误变化清零重数（情况变了不该按旧账复位）。
#[cfg(unix)]
#[derive(Debug, Default, Clone)]
struct Rescue {
    /// 上次复位的时刻（冷却节流锚点）；`None` = 还没复位过。
    last: Option<Instant>,
    /// 连续失败次数（原生会话建立成功即清零）。
    fails: u32,
    /// 上次失败原因（用于「错误变了就重数」）。
    reason: String,
}

/// 该不该自愈复位（纯函数）。
///
/// 连续失败到 [`RESET_AFTER_FAILS`] 且距上次复位已过 `cooldown` 才算到期。
#[cfg(unix)]
fn rescue_due(fails: u32, last: Option<Instant>, cooldown: Duration, now: Instant) -> bool {
    fails >= RESET_AFTER_FAILS && last.map_or(true, |t| now.duration_since(t) >= cooldown)
}

/// 统一退避表：模组 id → 退避状态。
#[derive(Default)]
struct RetryTable(Mutex<HashMap<u32, Retry>>);

impl RetryTable {
    /// 现在允许重试吗（没失败过 / 已过退避窗口）。
    fn due(&self, modem_id: u32, backend: Backend) -> bool {
        let g = self.0.lock().unwrap();
        match g.get(&modem_id) {
            None => true,
            Some(r) => match r.last {
                None => true,
                Some(t) => t.elapsed() >= retry_delay(backend, r.fails.max(1)),
            },
        }
    }

    /// 记一次失败。
    ///
    /// 错误**变化**时清零重数：情况变了（例如控制口刚出现），值得立刻再试一次，
    /// 但连续同一个错误必须持续退避，不能每轮硬砸。
    fn fail(&self, modem_id: u32, reason: String) {
        let mut g = self.0.lock().unwrap();
        let e = g.entry(modem_id).or_default();
        if e.reason != reason {
            e.fails = 0;
            e.reason = reason;
        }
        e.fails = e.fails.saturating_add(1);
        e.last = Some(Instant::now());
    }

    /// 成功：清零并删除（下次失败从第一档重新开始）。
    fn ok(&self, modem_id: u32) {
        self.0.lock().unwrap().remove(&modem_id);
    }

    /// 显式清退避（用户重开开关时用：不该让人等完一个 5 分钟的窗口）。
    fn clear(&self, modem_id: u32) {
        self.0.lock().unwrap().remove(&modem_id);
    }

    fn clear_all(&self) {
        self.0.lock().unwrap().clear();
    }
}

/// 算不出计划的原因（每一种都要能在页面上说清楚）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    /// MBIM 模式没有 APN（设备的 `CONNECT` 会直接失败）。
    MbimNeedsApn,
    /// 没能确定数据网卡（不知道拨谁）。
    NoDevice,
    /// 没找到 QMI/MBIM 控制口（`cdc-wdm` / `GobiQMI` / `mhi_QMI`）。
    NoWdm(String),
    /// 这个类型不归内置拨号器管（目前只做 QMI / MBIM）。
    Unsupported(String),
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlanError::MbimNeedsApn => {
                write!(
                    f,
                    "MBIM 模式必须给 APN（否则设备会拒绝 CONNECT），请先配置 APN"
                )
            }
            PlanError::NoDevice => write!(f, "没能确定这个模组的数据网卡"),
            PlanError::NoWdm(why) => write!(f, "{why}"),
            PlanError::Unsupported(why) => write!(f, "{why}"),
        }
    }
}

/// `host_dial_bin` 里的原生开关（`native` / `rust` / `builtin`，空值同义）。
///
/// 空值是历史默认（旧版本表示「按厂商标自动找二进制」）；外部二进制移除后
/// 它等同于内置实现，所以这里一并认。
pub fn is_native_bin_name(raw: &str) -> bool {
    let b = raw.trim();
    b.is_empty()
        || b.eq_ignore_ascii_case("native")
        || b.eq_ignore_ascii_case("rust")
        || b.eq_ignore_ascii_case("builtin")
}

/// 这个模组能不能交给内置后端（链路类型 + 厂商策略都支持才交给它）。
///
/// 链路类型走 `ensure_dial_kind` 而不是 `cached_dial_kind`：后者在「没拨过号、
/// 页面没拉过 `/api/dial`」时是空串，会把刚插上的 QMI/MBIM 模组全部判成
/// 「不接管」，拨号器永远不启动（根因与修复详见
/// [`crate::modem::model::Modem::ensure_dial_kind`]）。
#[cfg(unix)]
fn native_takes(modem: &Modem) -> bool {
    let kind = modem.ensure_dial_kind();
    let link = match kind.trim().to_ascii_lowercase().as_str() {
        "qmi" => native::vendors::DataLink::Qmi,
        "mbim" => native::vendors::DataLink::Mbim,
        _ => return false,
    };
    native::vendors::supports(modem.vendor(), link)
}

/// 旧配置里写了外部二进制名时提示一次（每进程一次，不刷日志）。
#[cfg(unix)]
fn warn_legacy_bin_once(state: &AppState) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    let raw = state.cfg.net.host_dial_bin.trim();
    if raw.is_empty() || is_native_bin_name(raw) || WARNED.swap(true, Ordering::Relaxed) {
        return;
    }
    log::warn!("配置 host_dial_bin = {raw:?} 已失效：厂商拨号器已移除，改用内置 QMI/MBIM 实现");
}

/// 数据网卡现在的链路事实（对齐上游 `hostDialHasAddr` + `hostDialHasCarrier`）。
///
/// 有地址（**IPv4 或 IPv6 任一有效**——纯 IPv6 卡 / IPv6-only APN 也常见），
/// 且（读得到载波时）载波为 1。只有地址、没载波 = 已经掉线（旧租约还挂着）；
/// 没地址直接不算在线。载波读不到（网卡刚好没了 / 平台不导出）时按「有载波」
/// 处理 —— 该情况由会话探活（`alive()`）兜底。
///
/// 返回 `false` 不代表立刻拆会话：调用方 [`DialerSupervisor::heal_due`]
/// 还有时长 / 限速 / 限次三道闸（刚拨号的前 60 秒是地址的正常协商窗口）。
#[cfg(unix)]
fn native_link_ok(dev: &str) -> bool {
    let dev = dev.trim();
    if dev.is_empty() {
        return false;
    }
    // iface_addrs_cached 已过滤 fe80::/10 链路本地地址，留下任一即为有效地址
    let has_addr = crate::modem::model::dial::iface_addrs_cached(dev)
        .iter()
        .any(|a| !a.trim().is_empty());
    if !has_addr {
        return false;
    }
    match std::fs::read_to_string(format!("/sys/class/net/{dev}/carrier")) {
        Ok(v) => v.trim() == "1",
        Err(_) => true,
    }
}

/// 从周期推送缓存判断「SIM 缺失 / 明确未注册」（C-30，**不发任何 AT**）。
///
/// 只认**新鲜且明确**的证据：缓存缺失（没人看过页面）、格式不认识、
/// 或网络正在搜索（stat=2）一律不拦 —— 门禁不能凭猜测阻止拨号。
/// 同理，注册查询失败（ERROR/超时）留下的**占位 stat=0**（缓存里没有 `known`
/// 标记，见 [`crate::modem::model::regstate::RegState`]）也不算「明确未注册」。
fn service_stop_from_facts(
    sim: Option<&serde_json::Value>,
    net: Option<&serde_json::Value>,
) -> Option<gate::Stop> {
    if let Some(v) = sim {
        // 字段缺失 = 未知；只有明确 false 才判「没有卡」
        if v.get("sim_present").and_then(|x| x.as_bool()) == Some(false) {
            return Some(gate::Stop {
                code: "sim_missing",
                text: "未检测到 SIM 卡（插好卡后会自动恢复拨号）".to_string(),
            });
        }
    }
    let v = net?;
    let mut stats = Vec::new();
    for key in ["cs_reg", "ps_reg", "reg_5g", "reg_eps"] {
        let Some(r) = v.get(key) else {
            continue;
        };
        // `known` 缺失 = 该域的 stat 是查询失败后的占位值（旧缓存或 `RegState::default()`），
        // 不是模组亲口说的「未注册」—— 不能拿占位值拦拨号。
        if r.get("known").and_then(|x| x.as_bool()) != Some(true) {
            continue;
        }
        if let Some(stat) = r.get("stat").and_then(|s| s.as_i64()) {
            stats.push(stat);
        }
    }
    if stats.is_empty() {
        return None;
    }
    // 1/5 = 已注册（本地/漫游）；2 = 正在搜索 —— 都还有希望，不该拦。
    if stats.iter().any(|s| *s == 1 || *s == 5 || *s == 2) {
        return None;
    }
    Some(gate::Stop {
        code: "no_service",
        text: "模组未注册上网络（检查 SIM 是否有信号）".to_string(),
    })
}

/// 自动连接的统一判定（纯函数，单测钉住所有拒绝理由）。
///
/// 输入全部是**已采集的事实**，这里不读时钟也不碰串口：
/// - `dial_enabled` / `auto_dial`：两个开关（`[net] dial_enabled` / `[net] auto_dial`）；
/// - `busy`：本模组已有拨号在执行（手动任务 or 本协调器自己派出的后台线程）；
/// - `backoff_due`：退避窗口是否已过（[`RetryTable::due`]）。
///
/// 拒绝理由的顺序也重要：先尊重「人」（`manual_stop`），再看开关，
/// 最后才是状态与退避 —— 这样日志里能说清「为什么这一轮没动它」。
pub fn auto_connect_allowed(
    st: &crate::modem::model::DialState,
    dial_enabled: bool,
    auto_dial: bool,
    busy: bool,
    backoff_due: bool,
) -> bool {
    if !dial_enabled || !auto_dial {
        return false;
    }
    if st.manual_stop {
        return false;
    }
    if st.state == DIAL_CONNECTED {
        return false;
    }
    // dialing 且确实有人在跑 → 等它；dialing 但没人跑（进程重启 / 上轮异常退出
    // 留下的标记）→ 允许重来，否则会永远卡在「拨号中」。
    if st.state == DIAL_DIALING && busy {
        return false;
    }
    if busy {
        return false;
    }
    backoff_due
}

/// 门禁事实的短时缓存（每模组一份）。
#[cfg(unix)]
#[derive(Default, Clone, Copy)]
struct GateCache {
    /// 飞行模式：(是否开启，None = 固件不支持查询) + 取到的时间。
    airplane: Option<(Option<bool>, Instant)>,
    /// 漫游：(是否应停) + 取到的时间。
    roam: Option<(bool, Instant)>,
}

/// 门禁事实的有效期。
///
/// 太短会把 AT 请求堆到信号采样上；太长会让「关了飞行模式仍被拦」多持续一轮。
/// 用户动开关会显式清缓存（见 [`DialerSupervisor::reset_backoff`]），
/// 所以 60 秒只影响外部变化（换运营商、漫游状态恢复）。
#[cfg(unix)]
const GATE_TTL: Duration = Duration::from_secs(60);

/// 拨号协调器（一个进程一个，挂在全局 [`supervisor`] 上）。
#[derive(Default)]
pub struct DialerSupervisor {
    /// 原生会话（按模组 id）。
    #[cfg(unix)]
    native: Mutex<HashMap<u32, native::Session>>,
    /// 统一退避表（两种后端共用一张，按模组隔离）。
    retry: RetryTable,
    /// 掉线自愈记账（「会话在跑但一直没地址」的重开计数，按模组隔离）。
    #[cfg(unix)]
    heal: Mutex<HashMap<u32, Heal>>,
    /// 自愈复位台账（原生路径连续失败的记账，按模组隔离）。
    #[cfg(unix)]
    rescue: Mutex<HashMap<u32, Rescue>>,
    /// 正在自愈复位的模组（复位线程要等 AT 口恢复，期间别再派拨号）。
    #[cfg(unix)]
    rescuing: Mutex<std::collections::HashSet<u32>>,
    /// 本协调器自己派出的 AT 拨号线程（模组 id）。
    ///
    /// 与 `Modem::dial_busy` 的分工：`dial_busy` 防的是**任何**两路拨号并发
    /// （含手动）；这里只防「协调器每 15 秒重复派活」。两者都查，避免
    /// 自动派出的线程还没拿到 `dial_busy` 时又被派一次。
    #[cfg(unix)]
    in_flight: Mutex<std::collections::HashSet<u32>>,
    /// 正在建原生会话的模组（`Session::start` 要几秒，期间可能被 `kick` 并发进入）。
    ///
    /// 没有它时，节拍循环与「用户点了拨号后的立即 kick」会同时看到「没有会话」，
    /// 于是各建一个 —— 模组只有一个数据承载，第二个请求会被拒，但第一路可能
    /// 已经被顶掉。加锁后同一模组同时只有一个建会话流程。
    #[cfg(unix)]
    starting: Mutex<std::collections::HashSet<u32>>,
    /// 每个模组的「停止代次」：`stop_session` / `stop_all` 每次 +1。
    ///
    /// `Session::start` 要好几秒，期间用户可能点了断开（会话已被 drain）；
    /// 建好后必须比对这一代次，晚到的会话不能再插回表里 —— 否则进程退出 /
    /// 用户断开后仍残留一条厂商侧数据呼叫（B-P2-3）。
    #[cfg(unix)]
    stop_gen: Mutex<HashMap<u32, u64>>,
    /// 门禁事实的短时缓存（飞行模式 / 漫游都各要发 AT，不能每轮都问）。
    ///
    /// 只在 `[net] dial_gate` 打开时才会被填写；默认 `off` 时这张表永远是空的，
    /// 即「不新增任何 AT 流量」。
    #[cfg(unix)]
    gate: Mutex<HashMap<u32, GateCache>>,
    /// 拨号意图台账（`manual_stop` 跨重启保留，B-P2-8）。
    ///
    /// 懒加载：首轮 `reconcile` 用 `AppState.config_path` 建（不改 lib.rs 的装配）。
    #[cfg(unix)]
    intent: OnceLock<crate::runtime::store::DialIntentStore>,
    /// 协调器单飞闸门（D-C-12）：节拍循环与 `kick` 并发进入会重复记账 /
    /// 重复发门禁 AT。拿不到就记一笔 pending，由持锁者跑完再来一轮。
    #[cfg(unix)]
    reconcile_gate: Mutex<()>,
    #[cfg(unix)]
    reconcile_pending: std::sync::atomic::AtomicBool,
    /// `AppState` 的句柄（[`Self::kick`] 用）。
    ///
    /// 为什么不是 kick 的入参：`/api/dial/connect` 这类**同步** handler 只拿得到
    /// `&AppState`（路由层统一签名），而 kick 必须把 `Arc` 移进后台线程。
    /// 进程内只有一个协调器，装配完 `AppState` 后 `arm` 一次即可 ——
    /// 异步任务那条路（`tasks.rs`）原本自己持有 `Arc`，一并统一到这里。
    state: OnceLock<Arc<AppState>>,
}

impl DialerSupervisor {
    pub fn new() -> Self {
        Self::default()
    }

    /// 停掉一个模组的会话并清退避（用户点了「断开」时调）。
    ///
    /// 顺序语义：只停**会话**，`DialState` 由 `Modem::hangup` 收尾（它会 bump
    /// 代次，作废所有在途流程）。这里不写状态，避免两个写入点。
    pub fn stop_modem(&self, modem_id: u32) {
        #[cfg(unix)]
        self.stop_session(modem_id);
        self.retry.clear(modem_id);
        // 用户主动断开不是「连续失败」：复位台账一并清掉，别让下次重开开关
        // 时因为旧账直接触发一次谁都没准备好的模组重启。
        #[cfg(unix)]
        {
            self.rescue.lock().unwrap().remove(&modem_id);
            self.gate.lock().unwrap().remove(&modem_id);
        }
    }

    /// 用户重新打开某个开关（拨号总开关 / 自动拨号 / 关飞行模式）时清退避：
    /// 不该让人等完一个已经毫无意义的 5 分钟窗口。
    pub fn reset_backoff(&self, modem_id: u32) {
        self.retry.clear(modem_id);
        #[cfg(unix)]
        {
            self.rescue.lock().unwrap().remove(&modem_id);
            // 门禁事实同样作废：否则「刚关了飞行模式」还要被 60 秒的旧值拦住。
            self.gate.lock().unwrap().remove(&modem_id);
        }
    }

    /// 同上，全部模组（开关是全局的）。
    pub fn reset_backoff_all(&self) {
        self.retry.clear_all();
        #[cfg(unix)]
        {
            self.rescue.lock().unwrap().clear();
            self.gate.lock().unwrap().clear();
        }
    }

    /// 挂上 `AppState`（进程启动时调一次；之后 [`Self::kick`] 才能用）。
    pub fn arm(&self, state: Arc<AppState>) {
        let _ = self.state.set(state);
    }

    /// 立刻跑一轮协调（不等 15 秒节拍）。
    ///
    /// 只在**后台线程**里跑：调用方刚下发完拨号，不想再等一个节拍才看到会话
    /// 建立，但也不能把请求本身拖住。并发安全由 `starting` 保证 ——
    /// 同一模组同时只会有一个建会话流程。
    ///
    /// QMI/MBIM 必须走这一步：`Modem::dial()` 对这两类只做「交办」，
    /// 真正的会话由本协调器建 —— 页面上点「拨号」后不 kick，就要干等最多
    /// 15 秒才从 `dialing` 变 `connected`。
    pub fn kick(&'static self) {
        let Some(state) = self.state.get().cloned() else {
            log::debug!("拨号协调器还没挂上 AppState，本次 kick 跳过");
            return;
        };
        crate::runtime::spawn_blocking_detached("dial-kick", move || self.reconcile(&state));
    }

    /// 全部停掉（进程退出）。
    pub fn stop_all(&self) {
        #[cfg(unix)]
        {
            {
                // 先 bump 所有已知代次：正在 `Session::start` 的线程醒来后会
                // 发现代次变了，主动拆掉刚建好的会话（B-P2-3）。正在建会话
                // 的模组还没进 `native` 表，必须从 `starting` 一并取。
                let mut ids: Vec<u32> = self.native.lock().unwrap().keys().copied().collect();
                ids.extend(self.starting.lock().unwrap().iter().copied());
                ids.sort_unstable();
                ids.dedup();
                for id in ids {
                    self.bump_stop_gen(id);
                }
            }
            let all: Vec<(u32, native::Session)> = self.native.lock().unwrap().drain().collect();
            for (id, mut s) in all {
                s.stop();
                log::info!("原生拨号：模组 {id} 随进程退出停止");
            }
            // 等在途 `Session::start` 收尾：它们醒来会发现 stop_gen 变了，
            // 会自己拆掉刚建好的会话。不等就退出会把已建好的呼叫留在模组侧
            // （Start 最长 120s，下次启动可能撞 0xe 残留被拒）。
            let deadline = Instant::now() + Duration::from_secs(8);
            while !self.starting.lock().unwrap().is_empty() {
                if Instant::now() >= deadline {
                    log::warn!("退出时仍有原生会话在建，超过 8 秒未收尾（残留由下次启动清理）");
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    /// 每轮组网循环（15 秒）调用：**所有**后端的连接决策都在这里。
    ///
    /// 单飞（D-C-12）：节拍循环与用户操作触发的 `kick` 可能撞车；并发跑两遍
    /// 会重复记自愈次数、重复发门禁 AT。拿不到闸门就把这次请求记成 pending，
    /// 由持锁者跑完当前一轮后再补一轮 —— `kick()` 的公共签名不变。
    ///
    /// 顺序：先回收已消失模组的会话，再逐台判定（原生 / AT 二选一）。
    #[cfg(unix)]
    pub fn reconcile(&self, state: &AppState) {
        let _gate = match self.reconcile_gate.try_lock() {
            Ok(g) => g,
            Err(_) => {
                self.reconcile_pending
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                log::debug!("拨号协调器已有一轮在跑，本次请求记入待跑");
                return;
            }
        };
        loop {
            self.reconcile_once(state);
            // 跑的过程中有人来过 ⇒ 再补一轮（例如用户刚点的手动拨号）
            if !self
                .reconcile_pending
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                break;
            }
        }
    }

    #[cfg(unix)]
    fn reconcile_once(&self, state: &AppState) {
        warn_legacy_bin_once(state);
        let running: Vec<std::sync::Arc<Modem>> = state.mgr.all();
        let ids: Vec<u32> = running.iter().map(|m| m.id).collect();
        let intent = self.intent.get_or_init(|| {
            crate::runtime::store::DialIntentStore::new(
                crate::runtime::store::dial_intent_file(&state.config_path),
            )
        });

        // 模组没了 → 先收，避免拔掉后还挂着
        let gone: Vec<u32> = self
            .native
            .lock()
            .unwrap()
            .keys()
            .copied()
            .filter(|id| !ids.contains(id))
            .collect();
        for id in gone {
            log::info!("原生拨号：模组 {id} 已不在，停掉会话");
            self.forget_modem_session(id);
        }

        for modem in running {
            if !modem.is_running() {
                // 短暂 not-running（掉线重探 / 用户关开关）和「模组没了」必须
                // 走同一套清理：否则旧的退避、自愈复位账、门禁缓存都还在，
                // 模组回来时这些「上一段生命」的账直接生效（B-P2-9）。
                self.forget_modem_session(modem.id);
                continue;
            }
            // 重启后的首轮：先把「用户断开」的意图从盘上恢复回来，再决定拨不拨。
            self.sync_dial_intent(intent, &modem);
            if native_takes(&modem) {
                self.reconcile_native_one(state, &modem);
            } else {
                // 类型切走（例如用户把 usbnet 从 qmi 改成 rndis）时，
                // 旧的原生会话必须收掉，否则两条路径会同时持有承载。
                self.stop_session(modem.id);
                self.reconcile_at_one(state, &modem);
            }
        }
    }

    /// 非 Unix：没有 sysfs / 控制口，什么都不做（与旧实现一致）。
    #[cfg(not(unix))]
    pub fn reconcile(&self, _state: &AppState) {}
}

#[cfg(unix)]
impl DialerSupervisor {
    /// 模组离开（拔掉 / 关掉 / 重探）时的统一清理。
    ///
    /// 会话、退避、自愈复位账、在途标记、门禁缓存、netprov 设备台账都要清，
    /// 否则模组下次回来会继承「上一段生命」的状态（B-P2-9）。
    fn forget_modem_session(&self, modem_id: u32) {
        self.stop_session(modem_id);
        self.retry.clear(modem_id);
        self.rescue.lock().unwrap().remove(&modem_id);
        self.in_flight.lock().unwrap().remove(&modem_id);
        self.gate.lock().unwrap().remove(&modem_id);
        crate::netprov::provision::forget_device(modem_id);
    }

    /// 取缓存里的「SIM 缺失 / 未注册」事实（C-30）。只读 `AppState.cache`，
    /// 不发 AT；缓存过期就当未知（不拦）。
    fn service_stop(&self, state: &AppState, modem: &Modem) -> Option<gate::Stop> {
        const SIM_TTL_MS: u64 = 10 * 60 * 1000;
        const NET_TTL_MS: u64 = 3 * 60 * 1000;
        let sim = state
            .cache
            .get("modem", modem.id)
            .filter(|(_, age)| *age <= SIM_TTL_MS)
            .map(|(v, _)| v);
        let net = state
            .cache
            .get("network", modem.id)
            .filter(|(_, age)| *age <= NET_TTL_MS)
            .map(|(v, _)| v);
        service_stop_from_facts(sim.as_ref(), net.as_ref())
    }

    /// 这台模组在拨号意图台账里的键。
    ///
    /// 用 **USB 身份 + 总线路径**（跨重启稳定）而不是模组 id：id 是发现顺序，
    /// 重启后可能变。取不到 USB 拓扑（PCIe / 纯串口）时退回端口名 —— 不完美，
    /// 但总比「重启就忘」强。
    fn intent_key(modem: &Modem) -> Option<String> {
        let port = modem.port();
        if let Some(u) = crate::modem::usbdev::identity_for_tty(&port) {
            if !u.bus_path.is_empty() {
                return Some(format!("usb:{}:{}@{}", u.vid, u.pid, u.bus_path));
            }
        }
        let port = port.trim();
        (!port.is_empty()).then(|| format!("port:{port}"))
    }

    /// 恢复 / 写穿「用户断开」的意图（B-P2-8）。
    ///
    /// 两个方向，都只在**状态与盘上不一致**时才动盘：
    ///   · 盘上 manual_stop=true 而本次启动还没发生过任何拨号意图（epoch=0）
    ///     ⇒ 恢复（用户断开后重启不该自动重拨）；
    ///   · 内存 manual_stop=true ⇒ 落盘（用户刚点的断开要跨重启）；
    ///   · 内存已重新拨过号（epoch>0 且 manual_stop=false）⇒ 清掉旧记录。
    fn sync_dial_intent(
        &self,
        intent: &crate::runtime::store::DialIntentStore,
        modem: &Modem,
    ) {
        let Some(key) = Self::intent_key(modem) else {
            return;
        };
        let st = modem.dial_status();
        if st.manual_stop {
            let reason = if st.stop_reason.trim().is_empty() {
                "manual_stop".to_string()
            } else {
                st.stop_reason.clone()
            };
            let changed = intent
                .get(&key)
                .map(|r| !r.manual_stop || r.stop_reason != reason)
                .unwrap_or(true);
            if changed {
                intent.set(
                    &key,
                    crate::runtime::store::DialIntentRecord {
                        manual_stop: true,
                        stop_reason: reason,
                        updated_at: crate::logging::unix_now(),
                    },
                );
            }
            return;
        }
        match intent.get(&key) {
            Some(rec) if rec.manual_stop && modem.dial_epoch() == 0 => {
                modem.restore_manual_stop(&rec.stop_reason);
                log::info!(
                    "原生拨号：模组 {} 恢复重启前的断开意图（manual_stop），自动组网保持暂停",
                    modem.id
                );
            }
            // 本次启动里已经重新拨过号：旧的断开意图作废
            Some(rec) if rec.manual_stop => {
                intent.clear(&key);
            }
            _ => {}
        }
    }

    /// 停掉一个模组的原生会话（重复调用安全；**不清退避**）。
    fn stop_session(&self, modem_id: u32) {
        // 作废「正在建」的那一路：它建好后会比对代次，失配就自己拆掉。
        #[cfg(unix)]
        self.bump_stop_gen(modem_id);
        let s = self.native.lock().unwrap().remove(&modem_id);
        if let Some(mut s) = s {
            s.stop();
            log::info!("原生拨号：模组 {modem_id} 会话已停止");
        }
        // 会话被策略/用户停掉 = 「模组没了」这一类：自愈计数清零
        self.heal.lock().unwrap().remove(&modem_id);
    }

    /// 停止代次 +1，并返回新值（建会话前后各取一次做比对）。
    #[cfg(unix)]
    fn bump_stop_gen(&self, modem_id: u32) -> u64 {
        let mut g = self.stop_gen.lock().unwrap();
        let e = g.entry(modem_id).or_insert(0);
        *e = e.wrapping_add(1);
        *e
    }

    /// 读取当前停止代次（未出现过 = 0）。
    #[cfg(unix)]
    fn stop_generation(&self, modem_id: u32) -> u64 {
        self.stop_gen
            .lock()
            .unwrap()
            .get(&modem_id)
            .copied()
            .unwrap_or(0)
    }

    /// 掉线自愈判定（纯决策，移植自上游 `hostDialRestartDue`）。
    ///
    /// 输入 `link_ok` = 数据网卡现在有地址且有载波。有地址 ⇒ 计数清零、不动作；
    /// 没地址且（会话跑满 [`HEAL_AFTER`]、距上次重开超过 [`HEAL_GAP`]、
    /// 次数未到 [`HEAL_MAX`]）⇒ 记一次并返回次数（调用方据此重开会话）。
    fn heal_due(&self, modem_id: u32, started: Instant, link_ok: bool) -> Option<u32> {
        let mut g = self.heal.lock().unwrap();
        if link_ok {
            g.remove(&modem_id);
            return None;
        }
        let st = g.entry(modem_id).or_default();
        if st.count >= HEAL_MAX {
            return None; // 连开这么多次还没好：只在日志里提醒（调用方已记录），不再打转
        }
        if let Some(last) = st.last {
            if last.elapsed() < HEAL_GAP {
                return None;
            }
        }
        if started.elapsed() < HEAL_AFTER {
            return None; // 刚拉起来先给它时间拨（拨号器自己的 udhcpc 可能马上就装地址）
        }
        st.last = Some(Instant::now());
        st.count += 1;
        Some(st.count)
    }

    /// 该不该继续托管这个模组（开关 + 用户意图 + [`gate`] 里的可配置判据）。
    ///
    /// `host_dial` 只关**主机侧拨号器**，不影响 AT 路径 —— 两个开关管的是两件事，
    /// 所以 AT 路径调用时把 `host_dial` 按「不拦」传入（`at_path = true`）。
    #[cfg(unix)]
    fn gate_stop(
        &self,
        state: &AppState,
        modem: &Modem,
        st: &crate::modem::model::DialState,
        at_path: bool,
    ) -> Option<gate::Stop> {
        let level = gate::GateLevel::parse(&state.cfg.net.dial_gate);
        let facts = gate::Facts {
            host_dial: at_path || state.cfg.net.host_dial,
            dial_enabled: state.dial_enabled(),
            manual_stop: st.manual_stop,
            // 三档以外的判据**不查**：默认 off 时这里全是 None，连一条 AT 都不多发。
            airplane_on: if level.checks_extras() {
                self.airplane_fact(modem)
            } else {
                None
            },
            quota_blocked: if level.checks_extras() {
                Some(state.quota.get(modem.id).blocked)
            } else {
                None
            },
            roam_blocked: if level.checks_roam() {
                self.roam_fact(state, modem)
            } else {
                None
            },
        };
        gate::evaluate(level, &facts)
    }

    /// 飞行模式事实（60 秒缓存）。固件不支持查询时返回 `None`（不拦）。
    ///
    /// 锁只包住查表与写回，**AT 查询在锁外** —— `AT+CFUN?` 可能要一两秒，
    /// 拿着锁会让其它模组的门禁判定排队。
    #[cfg(unix)]
    fn airplane_fact(&self, modem: &Modem) -> Option<bool> {
        {
            let g = self.gate.lock().unwrap();
            if let Some(e) = g.get(&modem.id) {
                if let Some((v, at)) = e.airplane {
                    if at.elapsed() < GATE_TTL {
                        return v;
                    }
                }
            }
        }
        let a = modem.airplane();
        let v = if a.supported { Some(a.enabled) } else { None };
        self.gate
            .lock()
            .unwrap()
            .entry(modem.id)
            .or_default()
            .airplane = Some((v, Instant::now()));
        v
    }

    /// 漫游事实（60 秒缓存）。判据不齐全（`applies=false`）时返回「不拦」。
    ///
    /// 复用 [`Modem::roam_view`] 而不是另写一套报文：界面上的「数据漫游」开关
    /// 与这里判定必须同源，否则会出现「页面说会被停、拨号器照拨」的分裂。
    #[cfg(unix)]
    fn roam_fact(&self, state: &AppState, modem: &Modem) -> Option<bool> {
        {
            let g = self.gate.lock().unwrap();
            if let Some(e) = g.get(&modem.id) {
                if let Some((b, at)) = e.roam {
                    if at.elapsed() < GATE_TTL {
                        return Some(b);
                    }
                }
            }
        }
        let v = modem.roam_view(state.cfg.net.allow_roaming);
        // `effective = false` ⇔ 国际漫游且未授权（`applies=false` 时为 true）。
        let blocked = !v.effective;
        self.gate.lock().unwrap().entry(modem.id).or_default().roam =
            Some((blocked, Instant::now()));
        Some(blocked)
    }

    /// 原生后端（QMI/MBIM）的一轮对账。
    fn reconcile_native_one(&self, state: &AppState, modem: &std::sync::Arc<Modem>) {
        let id = modem.id;
        let st = modem.dial_status();
        if let Some(stop) = self.gate_stop(state, modem, &st, false) {
            if self.native.lock().unwrap().contains_key(&id) {
                log::info!("原生拨号：模组 {id} 停（{} / {}）", stop.code, stop.text);
                self.stop_session(id);
                // manual_stop 由 hangup 收尾（已经是 idle）；策略停用必须落
                // disconnected，不能继续显示「已连接」。门禁命中时即便
                // manual_stop 也成立，也要把**更根本**的原因写进去（便于排障）。
                if !st.manual_stop || stop.code != "manual_stop" {
                    modem.note_stopped(stop.code, &stop.text);
                }
            }
            return;
        }

        // 自愈复位（[net] reset_before_dial，默认关）：连续失败到阈值后把模组
        // 重启一次。复位在工作线程里做（要等 AT 口恢复），期间本轮直接让路 ——
        // 复位中的模组既不能拨（AT 口没回来）也不该被退避日志刷屏。
        if state.cfg.net.reset_before_dial {
            if self.rescuing.lock().unwrap().contains(&id) {
                return;
            }
            let (fails, last) = {
                let g = self.rescue.lock().unwrap();
                g.get(&id).map(|r| (r.fails, r.last)).unwrap_or((0, None))
            };
            let cooldown = Duration::from_secs(
                state.cfg.net.reset_before_dial_cooldown.clamp(60, 3600) as u64,
            );
            if rescue_due(fails, last, cooldown, Instant::now()) {
                self.spawn_rescue(modem);
                return;
            }
        }

        // APN 四级回退（与一键拨号 / 自动拨号同一套优选语义，见
        // `params::pick_dial_context` 与 `apn_auto::decide`）：拨号状态里记的 →
        // 上次手动拨号用的 → **模组里已配置的上下文**（走 15 秒缓存）→
        // **按识别到的运营商下发预制 APN**（只读缓存证据，本线程不发 AT ——
        // APN 作为拨号器参数直接进 WDS Start / MBIM CONNECT，会话建立即生效）。
        // 早先只有前三级：固件里存了 APN 但从没在页面上拨过的 MBIM 模组，
        // 会陷入「算不出计划（缺 APN）→ 5 秒退避 → 再来」的死循环；
        // 而需要显式下发 APN 的模组（上下文为空）则永远拨不上。
        // 第 1 级必须过内部 APN 过滤：sync_dial_state 可能把 CGCONTRDP 报的
        // 第一个上下文（VoLTE 机型常见 ims/sos）写进 st.apn，拿它去 WDS Start /
        // MBIM CONNECT 会被拒（B-P1-4）。过滤后与第 2 级（独立字段）分工明确。
        let st_apn = st.apn.trim();
        let apn = if st_apn.is_empty() || is_internal_apn(st_apn) {
            let last = modem.last_dial_apn();
            if !last.is_empty() {
                last
            } else {
                crate::modem::model::pick_dial_context(&modem.params().contexts)
                    .map(|c| c.apn)
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        let s = modem.auto_apn_suggestion();
                        (!s.is_empty()).then_some(s)
                    })
                    .unwrap_or_default()
            }
        } else {
            st_apn.to_string()
        };
        let device = device_for(modem);
        let kind = modem.ensure_dial_kind();
        let plan = match native::plan_native(
            id,
            modem.vendor(),
            &kind,
            &apn,
            &device,
            state.wan_ipv6(),
            state.cfg.net.host_dial_pdn,
        ) {
            Ok(p) => p,
            Err(e) => {
                // 算不出计划时**没有会话可停**（压根还没建起来）。退避状态必须
                // 跨轮保留：否则「错误不变就静默 + 指数退避」整体失效（每轮
                // fails 从 0→1，退避永远停在第一档）。错误变化时才由 fail() 清零。
                //
                // 已有会话**不动**：算不出计划 ≠ 现有会话坏了（典型：控制口被
                // 临时占用、网卡名还没出现），贸然拆掉会把唯一能用的连接弄丢。
                let msg = e.to_string();
                // 缺 APN 不是「偶发失败」，重试再多次也不会自己好：把原因落到
                // 页面（stop_reason=no_apn），别让人只看到一条永久退避的日志（C-17）。
                if matches!(e, PlanError::MbimNeedsApn) {
                    modem.note_stopped(
                        "no_apn",
                        "MBIM 模式必须配置 APN：请在「拨号上网」里填写运营商 APN（或等自动识别完成）",
                    );
                }
                self.retry.fail(id, msg.clone());
                // 计划类错误（NoWdm / NoDevice / Unsupported / 缺 APN）是**配置/
                // 拓扑问题**，重试与复位都不会自己好：只记原因，不计入自愈复位
                // 的「连续失败」，避免每 5 次退避就把模组 `CFUN=1,1` 重启一遍
                // （会打断 AT 采样、短信、VoLTE，还掩盖真正原因）。
                self.note_native_config_error(id, &msg);
                log::warn!("原生拨号：模组 {id} 算不出计划: {e}");
                return;
            }
        };

        // 「链路事实」先探好（在拿会话表锁之前做，fork 不占锁 —— 见遗留问题
        // 「探活在全局会话表锁内执行」）：
        // 数据网卡有 IPv4 地址，且（读得到载波时）有载波。
        // 与上游口径一致：只有地址、没载波 = 已经掉线（旧租约还挂着）。
        let link_ok = native_link_ok(&device);

        // 已在跑同一个计划：探活；掉线就重建。
        //
        // 探活是一次控制口往返（QMI/MBIM 请求，最长 OP_TIMEOUT 15s），必须在
        // 全局会话表锁**之外**执行（B-P1-1）：某模组控制口卡死时，持锁探活会
        // 把其它模组的 stop / reconcile 和用户「断开」的 HTTP 线程一起拖住。
        // 做法：先把会话从表里**取出**，锁外探活，再决定放回还是停掉。
        let mut heal_only = false;
        enum Running {
            Same,
            Changed,
            None,
        }
        let running = {
            let g = self.native.lock().unwrap();
            match g.get(&id) {
                Some(s) if s.plan == plan => Running::Same,
                Some(_) => Running::Changed,
                None => Running::None,
            }
        };
        let mut candidate = match running {
            Running::Same => self.native.lock().unwrap().remove(&id),
            Running::Changed => {
                let old = self.native.lock().unwrap().remove(&id);
                // 连接参数变了（APN / PDN / IPv6 / 网卡）：按新计划重建。
                // 重建完成前状态是 dialing，页面不会假装还连着。
                let epoch = modem.dial_epoch();
                modem.note_native_down(epoch, "连接参数变化，重建会话");
                log::info!("原生拨号：模组 {id} 计划变化，重建会话");
                // 锁外停：控制口往返不占会话表
                if let Some(mut s) = old {
                    s.stop();
                }
                None
            }
            Running::None => None,
        };

        let probe = candidate.as_mut().map(|s| (s.alive(), s.started));
        match probe {
            Some((Some(false), _)) => {
                // 真掉线：先把权威状态拉回 dialing（页面立刻能看到），
                // **不置 manual_stop** —— 这不是用户的断开意图。
                let epoch = modem.dial_epoch();
                modem.note_native_down(epoch, "主机侧数据呼叫断开，准备重拨");
                log::warn!("原生拨号：模组 {id} 数据呼叫已断开，重拨");
                // 丢掉旧会话（锁外 stop），下面按同一计划重拨
                if let Some(mut s) = candidate.take() {
                    s.stop();
                }
            }
            // 传输层出错（None）不当作掉线：一次读超时不该把呼叫拆了。
            // 但还要看一眼「链路事实」：会话在跑、数据网卡却一直拿不到
            // 地址（或地址还在、载波没了）是掉线的另一种形态 —— 上游
            // hostDialRestartDue 的口径：跑满 60s 没地址就重开（限速限次），
            // 拿到地址即清零。QMI/MBIM 的会话状态可能停在已连接而承载早就
            // 废了（实测：模组重新枚举后 raw_ip 被复位，地址永远不来）。
            Some((_, started)) => {
                // 同参数下重复点「拨号」时，`dial_inner` 会先把状态写成
                // dialing（并 bump 代次），但会话其实还在跑、计划也没变。
                // 这条路径原先只做「掉线自愈」，没有第二个人把状态写回
                // connected —— 页面于是永久停在「拨号中」，直到会话真的
                // 掉了才有下一轮写入。这里按当前代次重新确认一次。
                // 只在「状态不是 connected」时写，避免每轮往 steps 里堆条目。
                if st.state != DIAL_CONNECTED {
                    let note = "会话仍在运行（连接参数未变），沿用现有数据呼叫";
                    if modem.note_native_up(modem.dial_epoch(), &format!("native-{kind}"), note) {
                        log::info!(
                            "原生拨号：模组 {id} 会话仍在运行，状态回写为已连接（重复拨号请求）"
                        );
                    }
                }
                match self.heal_due(id, started, link_ok) {
                    None => {
                        // 健康：放回会话表（探活期间若有别人放了新的会话，
                        // 就停掉我们这份，避免同一模组重复呼叫）。
                        let mut g = self.native.lock().unwrap();
                        if let std::collections::hash_map::Entry::Occupied(_) = g.entry(id) {
                            drop(g);
                            if let Some(mut dup) = candidate.take() {
                                dup.stop();
                            }
                        } else if let Some(s) = candidate.take() {
                            g.insert(id, s);
                        }
                        return;
                    }
                    Some(count) => {
                        let epoch = modem.dial_epoch();
                        modem.note_native_down(
                            epoch,
                            &format!("会话在跑但数据链路没有地址，重开原生会话（第 {count} 次）"),
                        );
                        log::warn!(
                            "原生拨号：模组 {id} 掉线自愈 —— 会话在跑但数据网卡一直没有地址（第 {count} 次重开，下一轮拉起）"
                        );
                        // 上游同口径：**只停不原地起** —— 控制口 / 承载留给
                        // 旧会话退干净，下一轮（≤15s）再拉起。
                        if let Some(mut s) = candidate.take() {
                            s.stop();
                        }
                        heal_only = true;
                    }
                }
            }
            None => {}
        }
        if heal_only {
            return;
        }

        if !self.retry.due(id, Backend::Native) {
            return;
        }

        // C-30：SIM 缺失 / 明确未注册时不再空拨（只读缓存，不发 AT）。
        // 这里已经过了「会话在跑」的分支，不会误拆在线连接。
        if let Some(stop) = self.service_stop(state, modem) {
            log::debug!("原生拨号：模组 {id} 本轮不拨（{}）", stop.code);
            modem.note_stopped(stop.code, &stop.text);
            return;
        }

        // 自动拨号开关（[net] auto_dial）关闭：不再**自主**新建会话（已在跑的
        // 会话在上面的分支里已经探活/放回，不受影响）。但用户刚在页面上点了
        // 「拨号」的交办必须放行 —— QMI/MBIM 的手动拨号就是靠本函数建会话的，
        // 一刀切会把「点拨号没反应」变成新的 bug（B-P2-5）。
        let manual_req = modem.manual_dial_requested();
        if !state.auto_dial() && !manual_req {
            log::debug!("原生拨号：模组 {id} 自动拨号已关闭（auto_dial=false），本轮不建会话");
            return;
        }

        // 同一模组同时只允许一个建会话流程（节拍循环与 kick 可能撞车）。
        {
            let mut g = self.starting.lock().unwrap();
            if !g.insert(id) {
                return;
            }
        }
        struct Starting(u32);
        impl Drop for Starting {
            fn drop(&mut self) {
                supervisor().starting.lock().unwrap().remove(&self.0);
            }
        }
        let _starting = Starting(id);

        // 拉起前先把模组侧还激活着的数据上下文释放掉（移植自上游
        // releaseHostDialDataContext：**每次**拉起拨号器之前都做 —— 固件自动连接 /
        // 换卡复位后的残留会话 / 用户在页面里激活过的上下文会占住唯一数据承载，
        // Start 被拒（QMUXError 0xe / MBIM CONNECT FAILURE）→ 会话建不起来 →
        // 页面「未运行」。真机记录：手工 AT+CGACT=0 后重拨立刻就能通）。
        // ⚠️ 释放失败不拦：那时 Start 会再被拒一次，由统一退避兜底（与上游一致）。
        if let Some(note) = modem.release_host_dial_contexts() {
            log::info!("原生拨号：模组 {id} 拉起前先让模组侧让出承载：{note}");
        }

        // 代次在**建会话之前**记下：建的过程中用户可能点断开（`hangup` bump），
        // 建好后必须再比对一次 —— 代次变了就立刻拆掉，别让没人要的连接挂着。
        let epoch = modem.dial_epoch();
        // ⚠️ 释放要占串口几秒，这期间用户可能点了「断开」（hangup 置 manual_stop
        // 并 bump 代次）—— 代次比对挡不住这种情况（bump 发生在取代次**之前**）。
        // 这里必须复查一次断开意图，否则会话被拉起来、状态又被 note_native_up
        // 改回 connected，用户的「断开」就被顶掉了。
        if modem.dial_status().manual_stop {
            log::info!("原生拨号：模组 {id} 拉起前发现用户已断开（manual_stop），本轮不建会话");
            return;
        }
        // 建会话要几秒，期间 stop_session / stop_all 可能已经把表 drain 了。
        // 记下停止代次，建好后必须在表锁内再比对（B-P2-3）。
        let stop_gen = self.stop_generation(id);
        // 已经过完全部门禁、真正要建会话：这一次「人点的拨号」交办到此消费。
        if manual_req {
            modem.take_manual_dial_request();
        }
        match native::Session::start(plan.clone()) {
            Ok(mut s) => {
                if !modem.dial_epoch_is(epoch) {
                    s.stop();
                    log::info!("原生拨号：模组 {id} 会话建好时代次已变，立即拆除");
                    return;
                }
                self.retry.ok(id);
                self.note_native_ok(id);
                log::info!("原生拨号：模组 {id} 拉起 {}", plan.describe());
                // 权威状态由后端回调写入（这是早先缺失的一环：页面永远停在拨号中）
                if !modem.note_native_up(epoch, &format!("native-{kind}"), &plan.describe()) {
                    s.stop();
                    return;
                }
                // 锁顺序固定为 stop_gen → native（stop_session 只在释放 stop_gen
                // 后才拿 native，不会形成环）。代次变了 / 槽位已被别人占了 ⇒
                // 这份会话是晚到的孤儿，锁外拆掉，绝不插回表里。
                {
                    let sg = self.stop_gen.lock().unwrap();
                    let stale = sg.get(&id).copied().unwrap_or(0) != stop_gen;
                    let mut g = self.native.lock().unwrap();
                    if stale || g.contains_key(&id) {
                        drop(g);
                        drop(sg);
                        s.stop();
                        log::info!("原生拨号：模组 {id} 会话建好时已被停止/替换，立即拆除");
                        return;
                    }
                    g.insert(id, s);
                }
            }
            Err(e) => {
                log::warn!(
                    "原生拨号：模组 {id} 建立会话失败（{}）: {e}",
                    plan.describe()
                );
                self.retry.fail(id, e.clone());
                self.note_native_fail(id, &e);
            }
        }
    }

    /// 计划类失败（配置/拓扑错误）：记录原因，但**不计入**复位次数。
    fn note_native_config_error(&self, modem_id: u32, reason: &str) {
        let mut g = self.rescue.lock().unwrap();
        let e = g.entry(modem_id).or_default();
        e.reason = reason.to_string();
        e.fails = 0;
    }

    /// 原生路径记一次失败（复位台账；错误变化清零重数，与退避表同口径）。
    fn note_native_fail(&self, modem_id: u32, reason: &str) {
        let mut g = self.rescue.lock().unwrap();
        let e = g.entry(modem_id).or_default();
        if e.reason != reason {
            e.fails = 0;
            e.reason = reason.to_string();
        }
        e.fails = e.fails.saturating_add(1);
    }

    /// 原生会话建立成功：复位台账清零（复位的「连续失败」从此重新数）。
    fn note_native_ok(&self, modem_id: u32) {
        self.rescue.lock().unwrap().remove(&modem_id);
    }

    /// 自愈复位（工作线程）：`AT+CFUN=1,1` → 等 AT 口恢复（最多
    /// [`RESET_WAIT_AT`]）→ 清退避，下一轮 reconcile 立即重拨。
    ///
    /// 复位期间 [`Self::rescuing`] 挡住该模组的对账；台账的 `last` 在**派发前**
    /// 记下 —— 节流从复位发起时刻起算，而不是恢复时刻。
    fn spawn_rescue(&self, modem: &std::sync::Arc<Modem>) {
        let id = modem.id;
        let fails = {
            let mut g = self.rescue.lock().unwrap();
            let e = g.entry(id).or_default();
            e.last = Some(Instant::now());
            e.fails
        };
        log::warn!(
            "原生拨号：模组 {id} 连续失败 {fails} 次，按 [net] reset_before_dial 自愈复位（AT+CFUN=1,1）"
        );
        if !self.rescuing.lock().unwrap().insert(id) {
            return;
        }
        struct Rescuing(u32);
        impl Drop for Rescuing {
            fn drop(&mut self) {
                supervisor().rescuing.lock().unwrap().remove(&self.0);
            }
        }
        let m = modem.clone();
        crate::runtime::spawn_blocking_detached("dial-rescue", move || {
            let _keep = Rescuing(id); // 线程结束（含 panic）自动摘牌
            let sup = supervisor();
            // 会话多半已经在失败时收掉了；复位前再收一次，别让旧会话占着控制口
            sup.stop_session(id);
            let epoch = m.dial_epoch();
            m.note_native_down(epoch, "连续拨号失败，复位模组后重试");
            if let Err(e) = m.reboot() {
                log::warn!("原生拨号：模组 {id} 复位指令下发失败（继续等 AT 口）: {e}");
            }
            if m.wait_at_ready(RESET_WAIT_AT) {
                log::info!("原生拨号：模组 {id} 复位完成、AT 口已恢复，清退避后重拨");
            } else {
                log::warn!(
                    "原生拨号：模组 {id} 复位后 {} 秒内 AT 口未恢复，交回退避节奏",
                    RESET_WAIT_AT.as_secs()
                );
            }
            sup.retry.clear(id);
        });
    }

    /// AT 路径的一轮对账（ECM / RNDIS / NCM / unknown）。
    ///
    /// 决策与原生后端共用 [`auto_connect_allowed`] 与同一张退避表；
    /// 真正的拨号在**工作线程**里跑，避免一条几十秒的 AT 流程把组网循环
    /// （其它模组的接口配置）堵住。
    fn reconcile_at_one(&self, state: &AppState, modem: &std::sync::Arc<Modem>) {
        let id = modem.id;
        let st = modem.dial_status();
        let busy = modem.dial_in_progress() || self.in_flight.lock().unwrap().contains(&id);
        // 门禁只拦「**新发起**」的 AT 拨号（`at_path = true` 表示不受 host_dial 管）。
        //
        // 已连接的 AT 会话不在这里拆：AT 路径没有会话句柄，唯一的拆法是
        // `hangup`，而 hangup 会置 `manual_stop`（等于替用户做了「断开」的决定）。
        // 已连接时命中的配额 / 飞行模式 / 漫游仍由各自既有处置负责
        // （配额循环关射频、飞行模式切 CFUN、漫游由界面开关），本模块只负责
        // 「别再发起新的空拨」并把原因写进状态。
        //
        // `dial_gate = off`（默认）时**整段跳过**：旧版 AT 路径对「开关关 / 手动断开」
        // 只是静默不拨（由下面的 `auto_connect_allowed` 拦住），不写状态。保持这条
        // 路径不变，才是「未启用时行为与现在一致」。
        let gate_on = gate::GateLevel::parse(&state.cfg.net.dial_gate) != gate::GateLevel::Off;
        if gate_on && st.state != DIAL_CONNECTED {
            if let Some(stop) = self.gate_stop(state, modem, &st, true) {
                if stop.code != "manual_stop" {
                    modem.note_stopped(stop.code, &stop.text);
                }
                return;
            }
        }
        // C-30：SIM 缺失 / 明确未注册时不再空拨（与原生路径同口径）。
        // 已连接的 AT 会话不在这里拆（同上面的理由：唯一拆法是 hangup）。
        if st.state != DIAL_CONNECTED {
            if let Some(stop) = self.service_stop(state, modem) {
                log::debug!("[auto-dial] 模组 #{} 本轮不拨（{}）", id, stop.code);
                modem.note_stopped(stop.code, &stop.text);
                return;
            }
        }
        if !auto_connect_allowed(
            &st,
            state.dial_enabled(),
            state.auto_dial(),
            busy,
            self.retry.due(id, Backend::At),
        ) {
            return;
        }

        let dial_enabled = state.dial_enabled();
        let activate_ims = state.cfg.dial.activate_ims;
        let m = modem.clone();
        let from_state = st.state.clone();
        self.in_flight.lock().unwrap().insert(id);
        let guard = InFlight(id);
        crate::runtime::spawn_blocking_detached("dial-at", move || {
            let _keep = guard; // 线程结束时（含 panic）自动清标记
            let sup = supervisor();
            // APN 智能配置：识别运营商（COPS/QNWINFO）→ 需要时下发预制 APN
            // （cmnet / 3gnet / ctnet / cbnet）→ 回读确认 → 才进拨号。
            // 识别失败 / 用户显式配置 / 自定义 APN 一律沿用现状（见 apn_auto::decide）。
            // 放在工作线程里做：这几条 AT 不能在组网循环里发（会推迟其它模组的接口对账）。
            let prep = m.auto_apn_prepare();
            if !prep.note.is_empty() {
                log::info!("[auto-dial] modem #{} APN 准备：{}", m.id, prep.note);
            }
            let req = crate::modem::model::DialRequest {
                cid: prep.cid,
                apn: prep.apn,
                pdp_type: prep.pdp_type,
                reconnect: false,
                force: false,
            };
            let r = m.dial(&req, dial_enabled, activate_ims);
            match r {
                Ok(_) => {
                    sup.retry.ok(m.id);
                    log::info!(
                        "[auto-dial] modem #{} 自动拨号成功（此前 state={from_state}）",
                        m.id
                    );
                }
                Err(e) => {
                    // 按**状态**分类，不靠错误文案：
                    //   · 仍是 idle ⇒ 用户断开 / 代次作废，不该记成失败；
                    //   · 仍是 dialing ⇒ 另一路（手动）正在拨，本次只是撞了 busy；
                    //   · failed ⇒ 真失败，进退避。
                    let now = m.dial_status().state;
                    if now == crate::modem::model::dial::DIAL_IDLE
                        || now == DIAL_DIALING
                        || now == DIAL_CONNECTED
                    {
                        log::debug!("[auto-dial] modem #{} 本次未完成（state={now}）：{e}", m.id);
                        return;
                    }
                    let msg = e.to_string();
                    let delay = retry_delay(Backend::At, 1).as_secs();
                    sup.retry.fail(m.id, msg.clone());
                    log::warn!(
                        "[auto-dial] modem #{} 自动拨号失败（至少 {delay} 秒后重试）: {msg}",
                        m.id
                    );
                }
            }
        });
    }
}

impl DialerSupervisor {
    /// 这个模组当前的后端状态（给 `/api/dial` 的 `host_dialer` 字段）。
    pub fn describe(&self, modem_id: u32) -> serde_json::Value {
        #[cfg(unix)]
        if let Some(s) = self.native.lock().unwrap().get(&modem_id) {
            return s.status();
        }
        let _ = modem_id;
        serde_json::Value::Null
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_facts_block_only_on_definite_bad_news() {
        let sim_absent = serde_json::json!({"sim_present": false});
        let sim_ok = serde_json::json!({"sim_present": true});
        let net_unreg = serde_json::json!({
            "cs_reg": {"stat": 0, "known": true}, "ps_reg": {"stat": 0, "known": true}
        });
        let net_searching = serde_json::json!({
            "cs_reg": {"stat": 0, "known": true}, "ps_reg": {"stat": 2, "known": true}
        });
        let net_roam = serde_json::json!({"ps_reg": {"stat": 5, "known": true}});
        // 查询失败留下的占位 stat=0（无 `known` 字段）不算「明确未注册」
        let net_placeholder = serde_json::json!({
            "cs_reg": {"stat": 0}, "ps_reg": {"stat": 0}
        });

        // 没卡 → sim_missing（即使网络缓存说已注册也不该有这种东西）
        assert_eq!(
            service_stop_from_facts(Some(&sim_absent), None)
                .unwrap()
                .code,
            "sim_missing"
        );
        // 明确未注册（0/0，真实解析出）→ no_service
        assert_eq!(
            service_stop_from_facts(Some(&sim_ok), Some(&net_unreg))
                .unwrap()
                .code,
            "no_service"
        );
        // 占位 stat=0（CREG?/CGREG? 回 ERROR 或超时的残影）→ 不拦
        assert!(service_stop_from_facts(Some(&sim_ok), Some(&net_placeholder)).is_none());
        // 正在搜索 / 已注册 / 漫游注册 → 不拦
        assert!(service_stop_from_facts(Some(&sim_ok), Some(&net_searching)).is_none());
        assert!(service_stop_from_facts(Some(&sim_ok), Some(&net_roam)).is_none());
        // 缓存缺失 / 字段不认识 → 未知，不拦
        assert!(service_stop_from_facts(None, None).is_none());
        assert!(service_stop_from_facts(None, Some(&serde_json::json!({}))).is_none());
        assert!(service_stop_from_facts(Some(&serde_json::json!({})), None).is_none());
    }

    #[test]
    fn native_bin_aliases_are_recognised() {
        for v in ["native", "NATIVE", "rust", "builtin", " Native ", "", "  "] {
            assert!(is_native_bin_name(v), "{v:?} 应识别为内置（含空值）");
        }
        for v in ["quectel-CM", "/usr/bin/native", "natives", "fibocom-dial"] {
            assert!(!is_native_bin_name(v), "{v:?} 不是内置开关");
        }
    }

    #[test]
    fn retry_delays_share_shape_but_differ_in_scale() {
        // 原生：快速重来（会话失败多为瞬时）
        assert_eq!(retry_delay(Backend::Native, 1).as_secs(), 5);
        assert_eq!(retry_delay(Backend::Native, 2).as_secs(), 10);
        assert_eq!(retry_delay(Backend::Native, 3).as_secs(), 20);
        assert_eq!(retry_delay(Backend::Native, 4).as_secs(), 40);
        assert_eq!(retry_delay(Backend::Native, 5).as_secs(), 60);
        assert_eq!(retry_delay(Backend::Native, 99).as_secs(), 60);
        // AT：持续前置条件，慢一点、封顶 300s（与 fm350 同量级）
        assert_eq!(retry_delay(Backend::At, 1).as_secs(), 30);
        assert_eq!(retry_delay(Backend::At, 2).as_secs(), 60);
        assert_eq!(retry_delay(Backend::At, 3).as_secs(), 120);
        assert_eq!(retry_delay(Backend::At, 4).as_secs(), 240);
        assert_eq!(retry_delay(Backend::At, 5).as_secs(), 300);
        assert_eq!(retry_delay(Backend::At, 99).as_secs(), 300);
    }

    #[test]
    fn retry_table_clears_on_changed_error_and_success() {
        let t = RetryTable::default();
        assert!(t.due(1, Backend::Native), "没失败过就该允许");
        t.fail(1, "A".into());
        assert!(!t.due(1, Backend::Native), "刚失败要退避");
        t.fail(1, "B".into());
        // 错误变化 → 重数（fails 回到 1，窗口 5 秒，仍然没到）
        assert!(!t.due(1, Backend::Native));
        t.ok(1);
        assert!(t.due(1, Backend::Native), "成功后清零，立刻允许");
    }

    #[test]
    fn auto_connect_rejects_each_reason() {
        use crate::modem::model::dial::{DIAL_CONNECTED, DIAL_DIALING, DIAL_FAILED, DIAL_IDLE};
        let mk = |state: &str, manual: bool| crate::modem::model::dial::DialState {
            state: state.into(),
            manual_stop: manual,
            ..Default::default()
        };
        // 正常空闲 → 允许
        assert!(auto_connect_allowed(
            &mk(DIAL_IDLE, false),
            true,
            true,
            false,
            true
        ));
        // 任一开关关掉 → 拒绝
        assert!(!auto_connect_allowed(
            &mk(DIAL_IDLE, false),
            false,
            true,
            false,
            true
        ));
        assert!(!auto_connect_allowed(
            &mk(DIAL_IDLE, false),
            true,
            false,
            false,
            true
        ));
        // 用户手动断开 → 拒绝（尊重人的意图）
        assert!(!auto_connect_allowed(
            &mk(DIAL_IDLE, true),
            true,
            true,
            false,
            true
        ));
        // 已连接 → 拒绝（复用现有连接，绝不无谓断开重拨）
        assert!(!auto_connect_allowed(
            &mk(DIAL_CONNECTED, false),
            true,
            true,
            false,
            true
        ));
        // 拨号中且确实有人在跑 → 等它
        assert!(!auto_connect_allowed(
            &mk(DIAL_DIALING, false),
            true,
            true,
            true,
            true
        ));
        // 拨号中但没人跑（重启残留）→ 允许重来，避免永远卡在「拨号中」
        assert!(auto_connect_allowed(
            &mk(DIAL_DIALING, false),
            true,
            true,
            false,
            true
        ));
        // 失败 + 退避未到 → 拒绝
        assert!(!auto_connect_allowed(
            &mk(DIAL_FAILED, false),
            true,
            true,
            false,
            false
        ));
        // 失败 + 退避已过 → 允许
        assert!(auto_connect_allowed(
            &mk(DIAL_FAILED, false),
            true,
            true,
            false,
            true
        ));
    }

    // ---------- 掉线自愈（移植自上游 hostDialRestartDue） ----------

    /// 把一个模组的自愈台账直接摆到「上次重开在 N 秒前」的状态。
    #[cfg(unix)]
    fn backdate_heal(sup: &DialerSupervisor, id: u32, last: Option<Instant>, count: u32) {
        sup.heal.lock().unwrap().insert(
            id,
            Heal {
                last: last.map(|t| t - Duration::from_secs(121)),
                count,
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn heal_is_due_only_after_grace_gap_and_budget() {
        let sup = DialerSupervisor::new();
        // 没地址但刚拉起来（60s 宽限内）→ 不动
        assert_eq!(sup.heal_due(1, Instant::now(), false), None);
        // 跑满宽限 → 第一次自愈
        let started = Instant::now() - Duration::from_secs(61);
        assert_eq!(sup.heal_due(1, started, false), Some(1));
        // 两次之间必须隔 HEAL_GAP（刚自愈过 → 不动）
        assert_eq!(sup.heal_due(1, started, false), None);
        // 上次自愈已过 HEAL_GAP → 再自愈，计数累加
        backdate_heal(&sup, 1, Some(Instant::now()), 1);
        assert_eq!(sup.heal_due(1, started, false), Some(2));
    }

    #[cfg(unix)]
    #[test]
    fn heal_stops_after_budget_and_resets_on_link() {
        let sup = DialerSupervisor::new();
        let started = Instant::now() - Duration::from_secs(61);
        // 连开 HEAL_MAX 次之后：不再打转（链路真坏了不能无限重开）
        backdate_heal(&sup, 2, Some(Instant::now()), HEAL_MAX);
        assert_eq!(sup.heal_due(2, started, false), None);
        // 有地址 ⇒ 清零（上游 resetHostDialRestart 的语义）
        backdate_heal(&sup, 3, Some(Instant::now()), HEAL_MAX);
        assert_eq!(sup.heal_due(3, started, true), None);
        assert!(!sup.heal.lock().unwrap().contains_key(&3), "有地址要清账");
    }

    #[cfg(unix)]
    #[test]
    fn native_link_ok_is_false_for_missing_iface() {
        // 测试机上不存在的网卡：没有地址 ⇒ 不在线（真实机器上由 sysfs / `ip` 决定）
        assert!(!native_link_ok("definitely-not-an-iface"));
        assert!(!native_link_ok("  "));
    }

    // ---------- 自愈复位（[net] reset_before_dial） ----------

    #[cfg(unix)]
    #[test]
    fn rescue_is_due_only_after_threshold_and_cooldown() {
        let now = Instant::now();
        let cd = Duration::from_secs(300);
        // 失败次数不够 ⇒ 永不复位（哪怕从没复位过）
        assert!(!rescue_due(RESET_AFTER_FAILS - 1, None, cd, now));
        // 够了且没复位过 ⇒ 到期
        assert!(rescue_due(RESET_AFTER_FAILS, None, cd, now));
        // 刚复位过（冷却期内）⇒ 不到期
        assert!(!rescue_due(RESET_AFTER_FAILS + 3, Some(now), cd, now));
        // 冷却已过 ⇒ 再到期
        let old = now - Duration::from_secs(301);
        assert!(rescue_due(RESET_AFTER_FAILS, Some(old), cd, now));
    }

    #[cfg(unix)]
    #[test]
    fn rescue_ledger_counts_like_the_backoff_table() {
        let sup = DialerSupervisor::new();
        // 错误变化 ⇒ 重数（与 RetryTable::fail 同口径）
        sup.note_native_fail(1, "A");
        sup.note_native_fail(1, "A");
        sup.note_native_fail(1, "B");
        let g = sup.rescue.lock().unwrap();
        assert_eq!(g.get(&1).unwrap().fails, 1, "错误变了从 1 重新数");
        drop(g);
        // 成功清账
        sup.note_native_ok(1);
        assert!(!sup.rescue.lock().unwrap().contains_key(&1));
    }
}
