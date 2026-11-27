//! 后台周期任务的 Tokio 调度骨架（替代「一条裸线程 + `thread::sleep`」）。
//!
//! ## 为什么还需要「阻塞池」
//!
//! 这些周期任务的单次 tick 几乎都是同步阻塞的（串口 AT、sysfs、uci fork、
//! SNTP UDP）。Tokio 的 async 不能直接跑它们，正确做法只有一个：**计时用
//! Tokio，执行用 `spawn_blocking`**。本模块把这对组合收敛到一处：
//!
//! ```text
//! async task（每条循环一个，极轻）
//!   └─ interval.tick() ──▶ spawn_blocking(tick)  ← 一次 tick 一个阻塞线程
//!         ▲                      │
//!         └──── 等它跑完再下一拍 ──┘   （天然防重入：上一拍没完不会叠第二拍）
//! ```
//!
//! ## 与旧 `runtime::supervise` 的差异
//!
//! | | 旧（裸线程） | 新（Tokio） |
//! | --- | --- | --- |
//! | 计时 | `thread::sleep` | `tokio::time::interval` + `MissedTickBehavior::Delay` |
//! | 退出 | 无（只能进程退出） | `watch` 广播，秒级停止 |
//! | panic | `catch_unwind` + 退避重启 | 同左（在阻塞闭包里 catch，保住本地状态） |
//! | 线程数 | 每条循环常驻 1 条 | 阻塞池按需借还（同一线程可服务多条循环） |
//!
//! 本地可变状态（URC 已见类别、上次短信刷新时刻、日志游标……）以 `S` 的形式
//! 在闭包里跨拍保留：每拍把 `(状态, 闭包)` 整体搬进阻塞线程，跑完再搬回来。
//! 这样既不引入跨 await 的锁，也不需要在启动时把状态塞进全局。

use std::panic::AssertUnwindSafe;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{interval, MissedTickBehavior};

/// 一条周期任务的描述。
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    /// 任务名（日志用）。
    pub name: &'static str,
    /// 节拍。
    pub period: Duration,
    /// 是否启动后立刻跑一拍（配额 / 定时任务 / 组网需要）。
    pub immediate: bool,
    /// tick panic 后的退避时间。
    pub backoff: Duration,
}

impl Spec {
    pub fn new(name: &'static str, period: Duration) -> Self {
        Self {
            name,
            period,
            immediate: false,
            backoff: Duration::from_secs(5),
        }
    }

    pub fn immediate(mut self) -> Self {
        self.immediate = true;
        self
    }

    pub fn backoff(mut self, backoff: Duration) -> Self {
        self.backoff = backoff;
        self
    }
}

/// 启动一条周期任务；`shutdown` 置 true 后不再跑下一拍。
///
/// `initial` 是该循环的本地可变状态，`tick` 每拍收到 `&mut S`。
/// 两条保证：
/// - **不重入**：本拍 `spawn_blocking` 完成（或 panic 被捕获）后才开始下一拍；
/// - **不丢状态**：panic 时状态随闭包一起搬回来，下一拍继续用（与旧
///   `supervise` 的「重启不重置 FnMut 捕获」语义一致）。
pub fn spawn<S, F>(
    spec: Spec,
    initial: S,
    tick: F,
    mut shutdown: watch::Receiver<bool>,
) where
    S: Send + 'static,
    F: FnMut(&mut S) + Send + 'static,
{
    if spec.period.is_zero() {
        log::warn!("后台循环 {} 的节拍为 0，已跳过启动", spec.name);
        return;
    }
    tokio::spawn(async move {
        let mut timer = interval(spec.period);
        // Delay：上一拍跑超时后，下一拍从「现在」重新计时，而不是补跑一串
        // （补跑对采样/巡检毫无意义，只会把串口灌爆）。
        timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // interval 的第一拍立即触发；先消费掉，再按 immediate 决定是否立刻跑。
        timer.tick().await;

        let mut holder = (initial, tick);

        if spec.immediate {
            holder = match run_once(spec, holder).await {
                Some(h) => h,
                None => return,
            };
        }

        loop {
            tokio::select! {
                _ = timer.tick() => {}
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
            match run_once(spec, holder).await {
                Some(h) => holder = h,
                None => break, // 运行时关闭 / 阻塞任务被取消
            }
        }
        log::debug!("后台循环 {} 已停止", spec.name);
    });
}

/// 跑一拍；返回搬回来的 `(状态, 闭包)`。`None` 表示任务被取消，调用方应停止。
async fn run_once<S, F>(
    spec: Spec,
    holder: (S, F),
) -> Option<(S, F)>
where
    S: Send + 'static,
    F: FnMut(&mut S) + Send + 'static,
{
    let joined = tokio::task::spawn_blocking(move || {
        let mut h = holder;
        let panicked = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let (state, tick) = &mut h;
            tick(state);
        }))
        .is_err();
        (h, panicked)
    })
    .await;

    match joined {
        Ok((h, false)) => Some(h),
        Ok((h, true)) => {
            log::error!(
                "后台循环 {} 崩溃（panic），{:.1} 秒后继续下一拍",
                spec.name,
                spec.backoff.as_secs_f32()
            );
            tokio::time::sleep(spec.backoff).await;
            Some(h)
        }
        Err(e) => {
            // 阻塞任务被取消（运行时关闭）或 catch_unwind 之外的地方炸了。
            log::error!("后台循环 {} 任务异常退出: {e}", spec.name);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn ticks_and_stops_on_shutdown() {
        let runs = Arc::new(AtomicUsize::new(0));
        let r = runs.clone();
        let (tx, rx) = watch::channel(false);
        spawn(
            Spec::new("test", Duration::from_millis(10)).immediate(),
            0u32,
            move |n| {
                *n += 1;
                r.fetch_add(1, Ordering::SeqCst);
            },
            rx,
        );

        // 等到至少 3 拍（immediate + 2 个节拍）
        for _ in 0..200 {
            if runs.load(Ordering::SeqCst) >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(runs.load(Ordering::SeqCst) >= 3, "应至少跑 3 拍");
        tx.send(true).unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let stopped = runs.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            stopped,
            "shutdown 后不应再跑"
        );
    }

    #[tokio::test]
    async fn panic_is_supervised_and_state_survives() {
        let runs = Arc::new(AtomicUsize::new(0));
        let r = runs.clone();
        let (tx, rx) = watch::channel(false);
        spawn(
            Spec::new("panic-test", Duration::from_millis(10))
                .immediate()
                .backoff(Duration::from_millis(5)),
            0u32,
            move |n| {
                *n += 1;
                r.fetch_add(1, Ordering::SeqCst);
                if *n == 1 {
                    panic!("boom");
                }
            },
            rx,
        );

        for _ in 0..200 {
            if runs.load(Ordering::SeqCst) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            runs.load(Ordering::SeqCst) >= 2,
            "panic 后应继续下一拍（状态不丢）"
        );
        tx.send(true).unwrap();
    }
}
