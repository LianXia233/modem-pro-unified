//! 后台热插拔巡检与定时任务循环（Tokio 周期任务）。
//!
//! 两条循环都由 [`crate::runtime::periodic`] 驱动：计时在 Tokio，单拍
//! （串口探测 / uci / AT 锁频段）在阻塞池。`shutdown` 置位后下一拍边界退出。

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

use crate::modem::ModemManager;
use crate::runtime::periodic::{self, Spec};

/// 起一个后台巡检按 `interval_secs` 周期发现新模组；`interval_secs <= 0` 时不启动。
pub fn spawn_scan(mgr: Arc<ModemManager>, interval_secs: i64, shutdown: &watch::Receiver<bool>) {
    if interval_secs <= 0 {
        log::warn!("scan_interval<=0：不启用后台巡检，仅启动时发现一次模组");
        return;
    }
    periodic::spawn(
        Spec::new("scan", Duration::from_secs(interval_secs as u64)),
        mgr,
        move |mgr| {
            let added = mgr.discover(false);
            if added > 0 {
                log::info!("巡检发现新增模组 {added} 个");
            }
        },
        shutdown.clone(),
    );
}

/// 起一个后台任务按 `interval_secs` 周期执行 `tick`；**启动先补跑一轮**。
///
/// 定时动作（锁频段/锁基站）必须到点就执行，不看有没有客户端在线 —— 与配额同一口径。
/// 补跑让"进程重启前几分钟内该做但还没来得及做"的槽位补上（15 分钟窗口内的去重
/// 由台账 `slots` 保证，见 modem/model/schedule.rs 的 `due_phases`）。
pub fn spawn_schedule(
    interval_secs: i64,
    tick: impl Fn() + Send + 'static,
    shutdown: &watch::Receiver<bool>,
) {
    if interval_secs <= 0 {
        log::warn!("schedule_interval<=0：不启动定时任务循环，到点动作不会执行");
        return;
    }
    periodic::spawn(
        Spec::new("schedule", Duration::from_secs(interval_secs as u64)).immediate(),
        tick,
        move |tick| tick(),
        shutdown.clone(),
    );
}
