//! 后台采样循环：信号 / 网络 / 流量周期采样、波动记录、配额评估与推送。
//!
//! ## 调度模型（本轮改造）
//!
//! 每条循环都是一个 Tokio 周期任务（[`crate::runtime::periodic`]）：
//! **计时走 `tokio::time::interval`，单拍执行走 `spawn_blocking`**。单拍内的
//! AT/sysfs/uci 都是同步阻塞的，放进阻塞池后既不会卡 reactor，也不会像旧实现
//! 那样常驻一条 `thread::sleep` 裸线程。`shutdown` 置位后，下一条拍边界即退出。
//!
//! 分三类，判据如下：
//!
//! | 循环 | 判据 | 说明 |
//! | --- | --- | --- |
//! | `push` / `traffic` | **只看主动客户端** | 有人在看才发 AT；只有屏挂着时一个 AT 都不发 |
//! | `quota` / `schedule` | **不看客户端** | 配额 24 小时都得生效，没人看页面也得按量断网 |
//! | `change` | **只在没人看时** | 让采样历史保持连续；有人看时查询顺手记就够了 |
//! | `logs` | 有客户端（含屏） | 一个字节都不多读 |
//!
//! `schedule` 循环由 `http::serve` 单独接线（它需要 `schedule_interval`，见
//! `runtime::scheduler::spawn_schedule`）。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::logging::unix_now;
use crate::modem::at::{UrcKind, UrcLine};
use crate::modem::model::Modem;
use crate::runtime::periodic::{self, Spec};

use super::AppState;

/// 配额采样节拍（秒）。配额是「24 小时都得生效」的东西，不看有没有客户端在线。
const QUOTA_INTERVAL: u64 = 60;

/// 日志推送节拍（秒）：日志是给人看的，秒级足够。
const LOG_INTERVAL: u64 = 1;

/// 起全部后台循环（`http::serve` 装配完 `AppState` 后调用一次）。
pub fn spawn_all(state: &Arc<AppState>, shutdown: &watch::Receiver<bool>) {
    // 拨号协调器先挂上 AppState：之后任何入口（同步接口 / 异步任务 /
    // 开关变化）都能 `kick()` 立刻跑一轮协调，不必等 15 秒节拍。
    crate::runtime::dialer::supervisor().arm(state.clone());
    spawn_urc(state, URC_INTERVAL, shutdown);
    spawn_netprov(state, NETPROV_INTERVAL, shutdown);
    // 拨号决策（含 AT 路径的自动重拨）已全部并入 netprov 循环里的
    // `dialer::supervisor().reconcile()`：一个模组一个意图、一张退避表，
    // 不再有第二个「自动拨号守护」独立决策。
    spawn_push(state, state.cfg.server.push_interval, shutdown);
    spawn_status_push(state, shutdown);
    spawn_traffic(state, state.cfg.server.traffic_interval, shutdown);
    spawn_quota(state, QUOTA_INTERVAL, shutdown);
    if state.cfg.server.change_interval > 0 {
        spawn_change(state, state.cfg.server.change_interval, shutdown);
    } else {
        log::info!("change_interval<=0：不启用后台采样，仅查询时顺手记录波动");
    }
    spawn_hotplug_notify(state, state.cfg.server.scan_interval, shutdown);
    let every =
        crate::config::parse_duration(&state.cfg.sim.hotswap_interval, Duration::from_secs(20));
    spawn_sim_watch(state, every, shutdown);
    if !state.cfg.server.log_file.trim().is_empty() {
        spawn_logs(state, LOG_INTERVAL, shutdown);
    }
}

/// URC 消费循环节拍（秒）：主动上报要尽快置脏，1 秒足够（置脏本身不发 AT）。
const URC_INTERVAL: u64 = 1;

/// 自动组网节拍（秒）：配置注释写的是「≤15 秒一轮就地生效」。
///
/// 取 15 而不是更短：每一轮都要跑两个 `uci show`（fork 两个进程），
/// 而且绝大多数轮次都是「无改动」—— 再快也只是空转。
const NETPROV_INTERVAL: u64 = 15;

/// 洪水丢弃告警的限流间隔：同一模组这么久才再喊一次（否则会被刷屏）。
const URC_DROP_WARN_EVERY: Duration = Duration::from_secs(30);

/// 「还有人在看」的判定窗口（秒）。
///
/// 采样循环原来是「有 WebSocket 主动客户端才发 AT」，可 LuCI 前端只走
/// **HTTP 轮询**（它连不上 WS：跨端口跨源，ucode 代理也转不了长连接）——
/// 于是 LuCI 用户一次采样都触发不了，快照里的块永远是空的。
///
/// 现在改成「有 WS 客户端，**或**最近这么久内有人拉过 HTTP 接口」。
/// 取 60 秒的理由：LuCI 前台轮询 3 秒、后台 15 秒，留足 4 倍裕量，
/// 页面开着就一直在采；关掉页面 1 分钟后自动停发 AT，省串口。
pub(crate) const VIEWER_WINDOW_S: i64 = 60;

/// `+CMTI` 触发重读短信的最小间隔：群发时会连续来好几条，每条的索引都指向
/// 同一个列表，重读一次就够，反复读只会把串口占满。
const SMS_REFRESH_MIN_GAP: Duration = Duration::from_secs(10);

/// URC 循环的本地状态（跨拍保留）。
/// 定时状态巡检推送节拍（秒）：每 30 秒检查一次是否到期，不看有没有页面在线。
const STATUS_PUSH_TICK: u64 = 30;

/// 定时状态巡检的本地计时（按模组记录上次推送时刻，Unix 秒）。
#[derive(Default)]
struct StatusPushLocal {
    last_qq: HashMap<u32, Instant>,
    last_fwd: HashMap<u32, Instant>,
}

/// 起定时状态巡检循环：向已启用且配置好的 QQ 机器人 / Webhook 周期性推送
/// 模组网络、信号与短信摘要（`[qq] status_push_minutes` / `[forward]` 同键）。
///
/// 间隔为 0 或两个通道都关闭时直接跳过启动，不占任何定时器。
fn spawn_status_push(state: &Arc<AppState>, shutdown: &watch::Receiver<bool>) {
    // 始终起循环：定时间隔可以在页面上从 0 改成非 0 而无需重启进程。
    let state = state.clone();
    periodic::spawn(
        Spec::new("status_push", Duration::from_secs(STATUS_PUSH_TICK)),
        StatusPushLocal::default(),
        move |local| status_push_tick(&state, local),
        shutdown.clone(),
    );
}

/// 定时状态巡检是否到期：用单调时钟计算已经过的时长，避免 NTP 回拨导致长延迟。
fn due(last: &Option<Instant>, now: Instant, minutes: u32) -> bool {
    match last {
        None => true,
        Some(prev) => now
            .checked_duration_since(*prev)
            .is_some_and(|d| d >= Duration::from_secs(minutes as u64 * 60)),
    }
}

/// 只有发送成功才推进计时；失败保留 due，让下一拍（30 秒后）重试当前周期，
/// 不因一次瞬时网络错误丢掉整段间隔（最长 24 小时）的巡检报告。
fn record_status_push(last: &mut HashMap<u32, Instant>, modem_id: u32, now: Instant, ok: bool) {
    if ok {
        last.insert(modem_id, now);
    }
}

fn status_push_tick(state: &AppState, local: &mut StatusPushLocal) {
    let qq_min = state.qq.status_push_minutes();
    let fwd_min = state.forward.status_push_minutes();
    let qq_ready = qq_min > 0 && state.qq.is_ready();
    let fwd_ready = fwd_min > 0 && state.forward.is_ready();
    if !qq_ready && !fwd_ready {
        return;
    }
    let now = Instant::now();
    for modem in state.mgr.all() {
        if !modem.is_running() {
            continue;
        }
        let qq_due = qq_ready && due(&local.last_qq.get(&modem.id).copied(), now, qq_min);
        let fwd_due = fwd_ready && due(&local.last_fwd.get(&modem.id).copied(), now, fwd_min);
        if !qq_due && !fwd_due {
            continue;
        }
        let (plain, md) = render_status_summary(state, &modem);
        let title = format!("模组 {} 状态巡检", modem.id);
        if qq_due {
            // QQ 只能被动回复：无窗口时暂缓本轮，等用户发消息后 30 秒内补发，
            // 不在无窗口时空转消耗节流配额或累加失败计数。
            if state.qq.has_passive_slot() {
                let r = state.qq.send_status(&plain, &md);
                let ok = r.is_ok();
                match r {
                    Ok(()) => log::info!("定时状态巡检：已通过 QQ 推送（模组 {}）", modem.id),
                    Err(e) => log::warn!("定时状态巡检 QQ 推送失败（模组 {}）: {e}", modem.id),
                }
                record_status_push(&mut local.last_qq, modem.id, now, ok);
            } else {
                log::debug!("定时状态巡检：QQ 暂无被动回复窗口，本轮暂缓（模组 {}）", modem.id);
            }
        }
        if fwd_due {
            let r = state.forward.send_status(&title, &plain);
            let ok = r.is_ok();
            match r {
                Ok(()) => log::info!("定时状态巡检：已通过 Webhook 转发（模组 {}）", modem.id),
                Err(e) => log::warn!("定时状态巡检 Webhook 转发失败（模组 {}）: {e}", modem.id),
            }
            record_status_push(&mut local.last_fwd, modem.id, now, ok);
        }
    }
}

/// 组装状态巡检文本（纯函数部分独立出来便于单测）。
pub(crate) fn format_status_summary(
    modem_id: u32,
    time: &str,
    signal: Option<&crate::modem::model::SignalInfo>,
    net: Option<&crate::modem::model::NetworkStatus>,
    sms_total: usize,
    sms_unread: usize,
) -> (String, String) {
    let mut lines: Vec<(String, String)> = Vec::new();
    lines.push(("时间".into(), time.to_string()));
    if let Some(n) = net {
        let tech = n
            .tech_label
            .clone()
            .or_else(|| n.tech.clone())
            .or_else(|| n.net_tech.clone())
            .unwrap_or_else(|| "未识别".into());
        lines.push(("网络".into(), tech));
        if let Some(op) = &n.operator {
            lines.push(("运营商".into(), op.clone()));
        }
        if let Some(band) = n
            .band_text
            .clone()
            .or_else(|| n.band_label.clone())
            .filter(|b| !b.trim().is_empty())
        {
            lines.push(("频段".into(), band));
        }
        lines.push(("PS 注册".into(), n.ps_reg.text.clone()));
    } else {
        lines.push(("网络".into(), "查询失败".into()));
    }
    if let Some(s) = signal {
        let rsrp = if s.nr_rsrp != 0 {
            format!("{} dBm", s.nr_rsrp)
        } else if (1..=31).contains(&s.rssi) {
            format!("{} dBm（CSQ）", s.rssi * 2 - 113)
        } else {
            "未上报".into()
        };
        let mut sig = format!("RSRP {rsrp}");
        if s.nr_rsrq != 0 {
            sig.push_str(&format!(" / RSRQ {} dB", s.nr_rsrq));
        }
        if s.nr_sinr != 0 {
            sig.push_str(&format!(" / SINR {} dB", s.nr_sinr));
        }
        lines.push(("信号".into(), sig));
    } else {
        lines.push(("信号".into(), "查询失败".into()));
    }
    lines.push((
        "短信".into(),
        format!("共 {sms_total} 条（未读 {sms_unread}）"),
    ));
    let plain = format!(
        "模组 {modem_id} 状态巡检\n{}",
        lines
            .iter()
            .map(|(k, v)| format!("{k}：{v}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let md = format!(
        "## 模组 {modem_id} 状态巡检\n{}",
        lines
            .iter()
            .map(|(k, v)| format!("- **{k}**：{v}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    (plain, md)
}

pub(crate) fn render_status_summary(
    state: &AppState,
    modem: &Modem,
) -> (String, String) {
    let signal = modem.signal().ok();
    let net = Some(modem.network_status(state.allow_roaming()));
    let (total, unread) = modem.sms_counts();
    format_status_summary(
        modem.id,
        &crate::logging::timestamp(),
        signal.as_ref(),
        net.as_ref(),
        total,
        unread,
    )
}

#[derive(Default)]
struct UrcLocal {
    /// 已经做过「开机首读短信」的模组（每会话一次）。
    sms_boot_read: std::collections::HashSet<u32>,
    /// 每个模组：已见过的类别（首见记一条 info，便于排障时知道这台模组会发什么）
    seen: HashMap<u32, Vec<UrcKind>>,
    /// 每个模组：上次洪水告警时刻（累计丢弃数是排障第一个该看的数）
    last_drop_warn: HashMap<u32, Instant>,
    /// 每个模组：上次因 `+CMTI` 重读短信的时刻（防批量到达时反复读）
    last_sms_read: HashMap<u32, Instant>,
}

/// URC 消费循环：把过滤层暂存的主动上报折算成脏标记，驱动巡检加速。
///
/// 边界（与其它循环一脉相承）：
/// - **不自己开串口**：只处理 `is_running()`（AT 口已打开）的模组，没人查询过的
///   模组不会被这个循环唤醒；
/// - **基本不发 AT**：只 `take_urc_lines()` 取走已暂存的行 —— 与查询共用同一把 AT 锁，
///   不会和命令收发抢串口，拿到锁后也只是 `mem::take` 一个 Vec。两个例外：
///   ① [`Modem::ensure_sms_urc`] 每会话补一次 `AT+CNMI`（拿到 OK 后就不再发）；
///   ② `+CMTI` 触发的一次短信重读（见 [`refresh_sms_on_urc`]）：新短信的内容没有
///   别的路径能拿到，且受节流约束；
/// - **只置脏、不改状态**：单字段注册态 URC 与 `n=0` 时的查询应答同形，不足以
///   推定状态，权威读数仍走既有查询路径（见 `model/urc.rs` 的取证表）。
///
/// 换来的收益：拔卡 / 插卡不用等 `hotswap_interval` 整轮，注册态变化不用等
/// `network_interval`，新短信不用手动刷页面 —— 两者都变成「下一拍就查」。
fn spawn_urc(state: &Arc<AppState>, interval: u64, shutdown: &watch::Receiver<bool>) {
    let state = state.clone();
    periodic::spawn(
        Spec::new("urc", Duration::from_secs(interval.max(1))),
        UrcLocal::default(),
        move |local| urc_tick(&state, local),
        shutdown.clone(),
    );
}

fn urc_tick(state: &Arc<AppState>, local: &mut UrcLocal) {
    for modem in state.mgr.all() {
        if !modem.is_running() {
            continue;
        }
        // 主动把 `+CMTI` 上报打开：MT5700 掉电后 CNMI 回到默认（0,0,0,0,0），
        // 不 arm 就永远没有 +CMTI，而「读短信」又只在收到 +CMTI 或用户点页面时
        // 发生 —— 死循环，重启后新短信既不进页面也不推微信。
        // 这个调用自带两道闸（只碰 MT5700/FM350、每会话一次），
        // 后续每一拍都是原子的 bool 读，不再占串口。
        modem.ensure_sms_urc();
        // 开机/复位后的首读：卡里已有的未读短信不会主动上报，没人开页面
        // 就永远不会进列表、不会推微信。每模组每进程只做一次（`refresh_sms_on_urc`
        // 自带 10 秒节流，且会顺带推送页面与微信）。
        if local.sms_boot_read.insert(modem.id) {
            refresh_sms_on_urc(state, &modem, &mut local.last_sms_read, true);
        }
        let lines = modem.take_urc_lines();
        if !lines.is_empty() {
            let act = crate::modem::model::urc_actions(&lines);
            if act.sim_dirty {
                modem.mark_sim_dirty();
            }
            if act.net_dirty {
                modem.mark_net_dirty();
            }
            for raw in &act.cusd {
                push_cusd(state, &modem, raw);
            }
            if act.sms_dirty {
                refresh_sms_on_urc(state, &modem, &mut local.last_sms_read, false);
            }
            log_urc(&modem, &lines, local.seen.entry(modem.id).or_default());
        }
        // 队列空也可能是被洪水阈值丢空了：丢弃数照样要看
        let dropped = modem.urc_dropped();
        if dropped > 0 {
            let now = Instant::now();
            let due = local
                .last_drop_warn
                .get(&modem.id)
                .map(|t| now.saturating_duration_since(*t) >= URC_DROP_WARN_EVERY)
                .unwrap_or(true);
            if due {
                local.last_drop_warn.insert(modem.id, now);
                log::warn!(
                    "模组 id={} 的 URC 已被洪水阈值累计丢弃 {} 行（上限 60 行/秒）：\
                     主动上报在被垃圾行淹没，相关加速会失灵",
                    modem.id,
                    dropped
                );
            }
        }
    }
}

/// 解析一条 `+CUSD:` 原文，写进模组缓存并推给页面。
///
/// 解析不了（模组回了条没见过的形态）只记日志：USSD 应答没有查询路径可以重读，
/// 但也不能因此把页面卡住。
fn push_cusd(state: &AppState, modem: &Modem, raw: &str) {
    match crate::modem::model::parse_cusd_line(raw) {
        Some(r) => {
            modem.set_ussd(r.clone());
            super::push::push_ussd(state, modem, &r);
        }
        None => log::debug!("模组 id={} 的 +CUSD 解不出状态码，已忽略：{raw}", modem.id),
    }
}

/// `+CMTI` 到达或开机首读：重读一次短信列表并推送（新短信的内容只有重读才拿得到）。
///
/// 节流 [`SMS_REFRESH_MIN_GAP`]：群发短信时 `+CMTI` 会连着来，每一条都重读一轮
/// `AT+CMGL` 会把串口占满。读失败不清缓存（旧列表比空列表诚实），只记日志。
/// `startup = true` 时 QQ 侧只把这份启动快照记为「已见基线」而不推送，避免每次
/// 重启都把卡里留存的已读 / 过期验证码重新排队补发。
fn refresh_sms_on_urc(
    state: &Arc<AppState>,
    modem: &Modem,
    last_read: &mut HashMap<u32, Instant>,
    startup: bool,
) {
    let now = Instant::now();
    let recent = last_read
        .get(&modem.id)
        .map(|t| now.saturating_duration_since(*t) < SMS_REFRESH_MIN_GAP)
        .unwrap_or(false);
    if recent {
        return;
    }
    last_read.insert(modem.id, now);
    match modem.read_sms() {
        Ok(list) => {
            // 企业微信推送走**独立阻塞任务**：一次 curl 最长 15 秒，放在 URC
            // 拍里会把下一拍（置脏/短信重读）整体推迟。先推页面，再后台发微信。
            {
                let st = state.clone();
                let id = modem.id;
                let batch = list.clone();
                crate::runtime::spawn_blocking_detached("sms-push", move || {
                    let pushed = st.wechat.push_new_sms(id, &batch);
                    if pushed > 0 {
                        log::info!("模组 id={id} 的新短信已推送到微信（{pushed} 条）");
                    }
                    let fwd = st.forward.push_new_sms(id, &batch);
                    if fwd > 0 {
                        log::info!("模组 id={id} 的新短信已转发到 Webhook（{fwd} 条）");
                    }
                    let qq = if startup {
                        st.qq.seed_startup_inbox(id, &batch);
                        0
                    } else {
                        st.qq.push_new_sms(id, &batch)
                    };
                    if qq > 0 {
                        log::info!("模组 id={id} 的新短信已推送到 QQ（{qq} 条）");
                    }
                });
            }
            super::push::push_sms(state, modem, &list);
            super::push::push_smscount(state, modem);
        }
        Err(e) => log::debug!("模组 id={} 收到新短信但重读失败: {e}", modem.id),
    }
}

/// 一条模组本轮消费掉的 URC：debug 打全量（每类计数 + 首条原文），首见类别另记 info。
fn log_urc(modem: &Modem, lines: &[UrcLine], seen: &mut Vec<UrcKind>) {
    let stats = crate::modem::model::kind_stats(lines);
    for s in &stats {
        if !seen.contains(&s.kind) {
            seen.push(s.kind);
            log::info!("模组 id={} 首次收到 URC {:?}：{}", modem.id, s.kind, s.first);
        }
    }
    let detail = stats
        .iter()
        .map(|s| format!("{:?}×{}（{}）", s.kind, s.count, s.first))
        .collect::<Vec<_>>()
        .join("，");
    log::debug!(
        "模组 id={} 消费 URC {} 条：{}",
        modem.id,
        lines.len(),
        detail
    );
}

/// 热插拔通知循环的本地状态。
#[derive(Default)]
struct HotplugLocal {
    last: Option<Vec<(u32, String, String)>>,
}

/// 模组列表变化时推 `modems`（热插拔 / 身份信息刷新后调用）。
///
/// 与查询驱动的循环无关：靠比对「模组签名」发现变化，不占串口。
/// 节拍与巡检一致（`scan_interval`，默认 3 秒）。
fn spawn_hotplug_notify(state: &Arc<AppState>, interval: i64, shutdown: &watch::Receiver<bool>) {
    let every = if interval <= 0 { 3 } else { interval as u64 };
    let state = state.clone();
    periodic::spawn(
        Spec::new("hotplug", Duration::from_secs(every)),
        HotplugLocal::default(),
        move |local| hotplug_tick(&state, local),
        shutdown.clone(),
    );
}

fn hotplug_tick(state: &AppState, local: &mut HotplugLocal) {
    // 巡检回收掉的模组：它们的状态缓存要跟着清。
    //
    // 放在推送判断**之前** —— 清缓存不该受「有没有人连着 WebSocket」影响，
    // 否则 LuCI 的 HTTP 轮询用户（连不上 WS）那边会一直攒着已拔掉模组的条目。
    for id in state.mgr.take_reaped() {
        state.cache.forget(id);
    }
    // 第一拍只建基线：启动时不推（旧实现也是先 sleep 再比对）
    let Some(prev) = local.last.take() else {
        local.last = Some(signature(state));
        return;
    };
    if state.ws.client_count() == 0 {
        local.last = Some(prev);
        return;
    }
    let now = signature(state);
    if now != prev {
        super::push::push_modems(state);
    }
    local.last = Some(now);
}

/// 模组列表签名（id + 口 + 型号）：任一项变了就算「列表变了」。
fn signature(state: &AppState) -> Vec<(u32, String, String)> {
    state
        .mgr
        .all()
        .iter()
        .map(|m| (m.id, m.port(), m.model().unwrap_or_default()))
        .collect()
}

/// 信号 / 网络周期推送的本地状态。
#[derive(Default)]
struct PushLocal {
    last_net: HashMap<u32, i64>,
    last_modem: HashMap<u32, i64>,
}

/// 信号 / 网络周期推送：没有主动客户端时整轮跳过，完全不碰串口。
///
/// 网络状态按 `network_interval` 节流（它一次要好几个 AT 往返，不能跟信号同节拍）。
fn spawn_push(state: &Arc<AppState>, interval: i64, shutdown: &watch::Receiver<bool>) {
    if interval <= 0 {
        log::warn!("push_interval<=0：不启用周期推送，仅靠页面主动查询刷新");
        return;
    }
    let state = state.clone();
    periodic::spawn(
        Spec::new("push", Duration::from_secs(interval as u64)),
        PushLocal::default(),
        move |local| push_tick(&state, local),
        shutdown.clone(),
    );
}

fn push_tick(state: &AppState, local: &mut PushLocal) {
    // 有 WebSocket 客户端，或最近有人拉过 HTTP 接口（LuCI 的轮询）：
    // 两类前端都算「有人在看」，别再只认 WS（见 VIEWER_WINDOW_S）。
    if !state.viewer_active(VIEWER_WINDOW_S) {
        return;
    }
    let net_due = network_due(state, &mut local.last_net);
    for modem in state.mgr.all() {
        if !modem.is_running() {
            continue;
        }
        super::push::push_signal(state, &modem);
        if net_due.contains(&modem.id) {
            super::push::push_network(state, &modem);
        }
        // SIM / 硬件参数按分钟级节流（换卡才会变，不跟秒级节拍抢串口），
        // 且只在缓存里还没有时才立刻补一次 —— 页面刚打开时靠它填首屏。
        if modem_due(state, &mut local.last_modem, &modem) {
            super::push::push_modem(state, &modem);
        }
    }
}

/// 本轮该不该刷 `modem` 块（SIM / 硬件参数）。
///
/// 两个条件满足其一：
/// - 缓存里还没有这个模组的 `modem` 块 —— 说明页面刚打开还没采过，立刻补一次；
/// - 距上次刷新已超过 [`super::push::MODEM_REFRESH_EVERY`]。
///
/// 「没采过就立刻采」这一条是有意的：否则 LuCI 首屏的 SIM 卡信息要干等 5 分钟。
fn modem_due(state: &AppState, last: &mut HashMap<u32, i64>, modem: &Modem) -> bool {
    let now = unix_now();
    let prev = last.get(&modem.id).copied().unwrap_or(0);
    let never = state.cache.get("modem", modem.id).is_none();
    if never || now - prev >= super::push::MODEM_REFRESH_EVERY {
        last.insert(modem.id, now);
        return true;
    }
    false
}

/// 流量采样循环：单独一个更短的节拍（默认 1 秒）。
///
/// 速度是「计数器差分」算出来的：采样越规律、间隔越短，读数越实时。
/// 有人看的时候顺带评估一次配额 —— 超限能立刻断，不用等 60 秒的配额循环。
fn spawn_traffic(state: &Arc<AppState>, interval: i64, shutdown: &watch::Receiver<bool>) {
    if interval <= 0 {
        log::warn!("traffic_interval<=0：不采样实时速率");
        return;
    }
    let state = state.clone();
    periodic::spawn(
        Spec::new("traffic", Duration::from_secs(interval as u64)),
        (),
        move |_| {
            if !state.viewer_active(VIEWER_WINDOW_S) {
                return;
            }
            for modem in state.mgr.all() {
                if !modem.is_running() {
                    continue;
                }
                super::push::push_traffic(&state, &modem);
                // 有人看的时候顺带评估配额：超限不用等下一轮配额循环
                super::quota::evaluate(&state, &modem);
            }
        },
        shutdown.clone(),
    );
}

/// 配额采样循环：**不看有没有客户端在线**。
///
/// 启动先跑一轮，把上次退出时「已限制」的状态恢复上（模组可能已经重新拨上了）。
fn spawn_quota(state: &Arc<AppState>, interval: u64, shutdown: &watch::Receiver<bool>) {
    let state = state.clone();
    periodic::spawn(
        Spec::new("quota", Duration::from_secs(interval)).immediate(),
        (),
        move |_| quota_tick_all(&state),
        shutdown.clone(),
    );
}

/// 一轮配额评估（每个在跑的模组一次）。
pub fn quota_tick_all(state: &AppState) {
    for modem in state.mgr.all() {
        if !modem.is_running() {
            continue;
        }
        let st = super::quota::evaluate(state, &modem);
        super::push::push_quota(state, &modem, &serde_json::to_value(st).unwrap_or_default());
    }
}

/// 后台采样循环的本地状态。
#[derive(Default)]
struct ChangeLocal {
    last_net: HashMap<u32, i64>,
}

/// 后台采样循环：只在**没有主动客户端**时跑，让采样历史保持连续。
///
/// 有人看的时候查询会顺手记录（`handlers/signal.rs` 等），没必要重复占串口。
fn spawn_change(state: &Arc<AppState>, interval: i64, shutdown: &watch::Receiver<bool>) {
    let state = state.clone();
    periodic::spawn(
        Spec::new("change", Duration::from_secs(interval as u64)),
        ChangeLocal::default(),
        move |local| change_tick(&state, local),
        shutdown.clone(),
    );
}

fn change_tick(state: &AppState, local: &mut ChangeLocal) {
    // 只在没人在看时补采样：有人看的时候查询会顺手记录，不必重复占串口
    if state.viewer_active(VIEWER_WINDOW_S) {
        return;
    }
    let net_due = network_due(state, &mut local.last_net);
    for modem in state.mgr.all() {
        if !modem.is_running() {
            continue;
        }
        super::push::push_signal(state, &modem);
        if net_due.contains(&modem.id) {
            super::push::push_network(state, &modem);
        }
    }
}

/// SIM 热插拔巡检：`[sim] hotswap_interval` 是「没有 URC 时的兜底轮询间隔」。
///
/// 循环本身跑得比较密（`SIM_WATCH_TICK`），但**只有到点或收到 URC 置脏才真去读 AT** ——
/// 这样拔卡能秒级发现，平时也不会一直占串口。写 `"0s"` = 关掉检查。
fn spawn_sim_watch(state: &Arc<AppState>, every: Duration, shutdown: &watch::Receiver<bool>) {
    if every.is_zero() {
        log::info!("hotswap_interval=0：不检查 SIM 热插拔");
        return;
    }
    let state = state.clone();
    periodic::spawn(
        Spec::new("sim-watch", crate::modem::model::SIM_WATCH_TICK),
        (),
        move |_| sim_watch_tick(&state, every),
        shutdown.clone(),
    );
}

fn sim_watch_tick(state: &AppState, every: Duration) {
    for modem in state.mgr.all() {
        if !modem.is_running() {
            continue;
        }
        let now = Instant::now();
        if !modem.sim_due(every, now) {
            continue;
        }
        let kind = modem.check_sim_hotswap(state.cfg.sim.hotswap_reset);
        if !kind.is_empty() {
            // 换卡 / 拔卡：旧卡的短信缓存不能留着（页面上会挂着别人的短信）
            modem.clear_sms_cache();
            super::push::push_sms(state, &modem, &[]);
            super::push::push_smscount(state, &modem);
            super::push::push_sim(state, &modem, &kind);
        }
    }
}

/// 日志推送的本地状态（`LogPusher` 首次执行时创建）。
#[derive(Default)]
struct LogsLocal {
    pusher: Option<super::logtail::LogPusher>,
}

/// 日志增量推送：有客户端在线才读文件。
fn spawn_logs(state: &Arc<AppState>, interval: u64, shutdown: &watch::Receiver<bool>) {
    let state = state.clone();
    periodic::spawn(
        Spec::new("logs", Duration::from_secs(interval)),
        LogsLocal::default(),
        move |local| {
            if state.ws.client_count() == 0 {
                return;
            }
            let pusher = local
                .pusher
                .get_or_insert_with(|| super::logtail::LogPusher::new(&state.cfg.server.log_file));
            let lines = pusher.read_new();
            super::push::push_logs(&state, &lines);
        },
        shutdown.clone(),
    );
}

/// 本轮该查网络状态的模组（按 `network_interval` 节流，每个模组独立计时）。
///
/// URC 置脏（注册态变了）⇒ 本轮立刻查，不等节流：脏标记取走即清，
/// 所以同一时刻只有一个循环会响应它，不会变成每拍都查。
fn network_due(state: &AppState, last: &mut HashMap<u32, i64>) -> Vec<u32> {
    let every = state.cfg.server.network_interval.max(1);
    let now = unix_now();
    let mut due = Vec::new();
    for modem in state.mgr.all() {
        if modem.is_running() && modem.take_net_dirty() {
            last.insert(modem.id, now);
            due.push(modem.id);
            continue;
        }
        let prev = last.get(&modem.id).copied().unwrap_or(0);
        if now - prev >= every {
            last.insert(modem.id, now);
            due.push(modem.id);
        }
    }
    due
}

/// 后台循环总数（供启动日志与单测核对接线是否齐全）。
///
/// 与 `spawn_all` 的接线逐项对应，顺序也一致：
/// - 恒定 6 个：urc / netprov / push / traffic / quota / hotplug；
/// - `change`：`change_interval > 0`；
/// - `sim_watch`：`hotswap_interval` 解析后非零（`spawn_sim_watch` 里判零跳过）；
/// - `logs`：`log_file` 非空。
///
/// `schedule` 不在其中：它由 `http::serve` 单独接线，不计入本函数。
pub fn loop_count(state: &AppState) -> usize {
    let mut n = 7; // urc / netprov / push / status_push / traffic / quota / hotplug
    if state.cfg.server.change_interval > 0 {
        n += 1;
    }
    let sim_every =
        crate::config::parse_duration(&state.cfg.sim.hotswap_interval, Duration::from_secs(20));
    if !sim_every.is_zero() {
        n += 1;
    }
    if !state.cfg.server.log_file.trim().is_empty() {
        n += 1;
    }
    n
}

/// 自动组网循环：把新插上的模组变成能上网的 WAN 接口（`[net] auto_wan`），
/// 同一轮里还托管 QMI/MBIM 的主机侧拨号器（`[net] host_dial`）。
///
/// 与其它循环的差别：它是唯一会**改系统配置**（UCI）的循环，所以边界更严 ——
/// - 只处理 `is_running()` 的模组；
/// - `diff_plan` 一条都不出时连 `uci commit` 都不跑（零写入 ⇒ 零 reload）；
/// - `auto_wan` 关着 / 没有 `uci`（非 OpenWrt）时**建接口**那段空操作，只记 debug；
/// - 但拨号器托管**照跑**：那两个开关管的是「建不建接口」，不是「谁拨号」。
fn spawn_netprov(state: &Arc<AppState>, interval: u64, shutdown: &watch::Receiver<bool>) {
    let state = state.clone();
    // 先跑一轮再进节拍（quota 循环同一模式）：启动时 HTTP 已就绪、后台
    // discover 正在收尾，立即跑一轮能让「已经就绪的路径」早 15 秒生效 ——
    // 接口早建起来，同一轮里的拨号器托管也早 15 秒看到模组（否则插上
    // QMI/MBIM 模组后要干等一个节拍周期拨号器才可能启动）。
    // 模组还没就绪时这一轮是空操作（`is_running` / uci diff 都会拦），
    // 下一节拍自然补上。
    periodic::spawn(
        Spec::new("netprov", Duration::from_secs(interval.max(1))).immediate(),
        (),
        move |_| crate::netprov::provision::run_once(&state),
        shutdown.clone(),
    );
}

#[cfg(test)]
mod tests {
    use super::{format_status_summary, QUOTA_INTERVAL};
    use std::time::{Duration, Instant};
    use crate::modem::model::{NetworkStatus, SignalInfo};

    #[test]
    fn quota_loop_ignores_clients() {
        // 配额是「24 小时都得生效」的东西：节拍固定，不看有没有客户端在线
        assert_eq!(QUOTA_INTERVAL, 60);
    }

    #[test]
    fn status_push_interval_uses_monotonic_elapsed() {
        let now = Instant::now();
        assert!(super::due(&None, now, 30));
        assert!(!super::due(&Some(now), now + Duration::from_secs(29 * 60), 30));
        assert!(super::due(&Some(now), now + Duration::from_secs(30 * 60), 30));
    }

    #[test]
    fn failed_status_push_keeps_due_for_retry() {
        let mut last = std::collections::HashMap::new();
        let t0 = Instant::now();
        super::record_status_push(&mut last, 1, t0, false);
        assert!(super::due(&last.get(&1).copied(), t0 + Duration::from_secs(30), 15));
        super::record_status_push(&mut last, 1, t0, true);
        assert!(!super::due(&last.get(&1).copied(), t0 + Duration::from_secs(14 * 60), 15));
        assert!(super::due(&last.get(&1).copied(), t0 + Duration::from_secs(15 * 60), 15));
    }

    #[test]
    fn status_summary_includes_network_signal_and_sms() {
        let sig = SignalInfo {
            rssi: 25,
            nr_rsrp: -95,
            nr_rsrq: -9,
            nr_sinr: 15,
            ..Default::default()
        };
        let net = NetworkStatus {
            operator: Some("中国移动".into()),
            tech_label: Some("NR5G-NSA".into()),
            ..Default::default()
        };
        let (plain, md) = format_status_summary(1, "2026-12-22 10:00", Some(&sig), Some(&net), 12, 3);
        assert!(plain.contains("模组 1 状态巡检"));
        assert!(plain.contains("中国移动"));
        assert!(plain.contains("RSRP -95 dBm"));
        assert!(plain.contains("SINR 15 dB"));
        assert!(plain.contains("共 12 条（未读 3）"));
        assert!(md.contains("## 模组 1 状态巡检"));
        assert!(md.contains("- **运营商**：中国移动"));
    }

    #[test]
    fn status_summary_falls_back_to_csq_and_reports_query_failure() {
        let sig = SignalInfo {
            rssi: 20,
            ..Default::default()
        };
        let (plain, _) = format_status_summary(2, "t", Some(&sig), None, 0, 0);
        assert!(plain.contains("RSRP -73 dBm（CSQ）"));
        assert!(plain.contains("网络：查询失败"));
        let (p2, _) = format_status_summary(2, "t", None, Some(&NetworkStatus::default()), 0, 0);
        assert!(p2.contains("信号：查询失败"));
    }
}
