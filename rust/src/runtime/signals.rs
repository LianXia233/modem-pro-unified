//! 退出信号处理（Ctrl-C / SIGTERM），Tokio 原生。
//!
//! 与旧实现的差别：不再用 `ctrlc` 在信号处理器里直接 `std::process::exit`
//! （那会把正在写台账/停拨号器的收尾流程拦腰截断）。现在信号 task 只做一件事：
//! 把 `shutdown` 置 true。真正的收尾链路统一在 `lib::run` 的 async 主流程里：
//!
//! ```text
//! SIGTERM/SIGINT
//!   └─ signals::install → watch::send(true)
//!        ├─ HTTP accept 循环退出（不再接新连接，3s 等在途请求）
//!        ├─ 所有周期循环在下一拍边界退出
//!        └─ lib::run 继续：删 PID → 刷台账 → 停拨号器（限时 5s）→ 返回
//! ```

use std::time::Duration;

use tokio::sync::watch;

/// 安装信号监听；收到 SIGINT/SIGTERM 后置位 `shutdown`。
///
/// 第二次信号视为「立刻退出」：避免用户按两次 Ctrl-C 仍然要等收尾超时。
pub fn install(shutdown: watch::Sender<bool>) {
    tokio::spawn(async move {
        // 第一次：优雅退出
        wait_once().await;
        log::info!("收到退出信号，开始优雅关闭（再按一次 Ctrl-C 将强制退出）");
        let _ = shutdown.send(true);

        // 第二次：兜底强制退出（收尾卡住时给运维一个逃生口）
        wait_once().await;
        log::warn!("收到第二次退出信号，强制退出");
        std::process::exit(1);
    });
}

/// 等一次终止信号（Unix: SIGINT/SIGTERM；其他平台: Ctrl-C）。
async fn wait_once() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(e) => {
                log::warn!("安装 SIGTERM 监听失败（{e}），只监听 Ctrl-C");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    // 给日志落盘一点时间，避免「退出日志」还没 flush 进程就没了
    tokio::time::sleep(Duration::from_millis(50)).await;
}
