//! modemd 库根。
//!
//! 各功能域拆成独立模块，`main.rs` 只负责调用 [`run`]。
//! 拆分口径：
//!   · `cli`      —— 命令行参数
//!   · `config`   —— 配置分节（server/serial/sms/sim/net/dial/modem/ui/wechat）
//!   · `logging`  —— 日志器与时间工具
//!   · `netprov`  —— 模组上线自动组网（纯策略 + UCI 薄 IO + 编排）
//!   · `ubus`     —— 与 rpcd 的会话交互（transport/rpc/session 分离）
//!   · `modem`    —— AT 收发 / 发现 / 模型 / 厂商 / 清单
//!   · `http`     —— Tokio 服务 / 路由 / 请求 / 响应 / 鉴权 / handlers
//!   · `runtime`  —— 运行时句柄 / PID / 信号 / 拨号器回收 / 周期任务
//!   · `wechat`   —— 企业微信推送（纯逻辑 + curl 传输 + 运行期状态）
//!   · `wanclient` —— netifd 接口拉起的子命令（原 `mp-client.sh`，Tokio 监管 udhcpc/odhcp6c）
//!
//! ## 进程生命周期（本轮 Tokio 化的总入口）
//!
//! ```text
//! main
//!  └─ run()
//!       ├─ 读配置 / 起日志 / 写 PID
//!       ├─ 建多线程运行时（worker=1..4，阻塞池上限 48，栈 512 KiB）
//!       ├─ 首次发现（spawn_blocking，不挡 HTTP）
//!       ├─ spawn_scan（Tokio 周期任务）
//!       ├─ http::serve(...)  ── 装配 AppState / 起所有周期循环 / accept 循环
//!       │      ▲
//!       │      └─ SIGINT/SIGTERM → watch(true) → accept 退出、循环在拍边界退出
//!       └─ 收尾：删 PID → 刷台账 → 停拨号器（限时 5s）→ 返回退出码
//! ```
//!
//! 旧实现里的 `ctrlc` 信号处理器直接 `std::process::exit(0)`，收尾流程
//! （刷节流中的台账 / 停 QMI 会话）会被拦腰截断；现在信号只置位，收尾在
//! async 主流程里按顺序完成。

// 宿主（Windows）只是开发期的编译检查目标：大量 Linux/OpenWrt 专用路径
// （sysfs / PCIe / QMI/MBIM / uci / netifd）在 cfg(unix) 下才会被调用。
// 统一豁免 dead_code，避免 `clippy -D warnings` 在宿主平台误报；
// 真正的目标平台（musl Linux）上该告警照常生效。
#![cfg_attr(not(unix), allow(dead_code))]

pub mod cli;
pub mod config;
pub mod error;
pub mod forward;
pub mod qq;
pub mod http;
pub mod logging;
pub mod modem;
pub mod netprov;
pub mod runtime;
pub mod ubus;
pub mod version;
pub mod wanclient;
pub mod wechat;

use std::sync::Arc;
use std::time::Duration;

use error::{msg, Result};

/// 装配并运行守护进程（阻塞直到收到退出信号或启动失败）。
pub fn run() -> Result<()> {
    let path = cli::config_path();
    // 配置读不了也照常起服务（兜底链见 config/loader.rs）：界面全丢比配置回默认值糟得多
    let cfg = config::load(&path);
    logging::init(&cfg.server.log_file, &cfg.server.log_level);
    log::info!(
        "modemd (rust) {} 启动，配置 {path}",
        version::build_version()
    );

    runtime::pid::write(&cfg.server.pid_file);

    let atport = Arc::new(runtime::store::AtPortStore::new(
        runtime::store::atport_file(&path),
    ));
    let atport_bind = Arc::new(runtime::store::AtPortBindStore::new(
        runtime::store::atport_bind_file(&path),
    ));
    let mgr = Arc::new(modem::ModemManager::new(
        cfg.clone(),
        atport.clone(),
        atport_bind.clone(),
    ));

    let rt = build_runtime()?;
    runtime::set_runtime_handle(rt.handle().clone());

    let pid_file = cfg.server.pid_file.clone();
    let scan_interval = cfg.server.scan_interval;
    let result = rt.block_on(async move {
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        runtime::signals::install(shutdown_tx);

        // 首次发现放到**后台**：HTTP 必须先起来。
        //
        // 原来是同步 `discover(true)` 挡在 `http::serve` 前面。实机（FM350-GL）上
        // 这台机器有 7 个 `/dev/ttyUSB*`，只有 ttyUSB4 是 AT 口，其余每个都要等
        // 探测超时 —— 启动到 HTTP 可用整整 **40 秒**，这 40 秒里 LuCI 所有页面都是
        // 「modemd 无响应」。放到后台后页面秒开，模组列表几秒后自己填上
        //（页面本来就在轮询 `/api/snapshot`，`modems` 会随之更新）。
        //
        // `discover` 内部有互斥锁，与后面的周期巡检、页面的 `?discover=1` 并发安全。
        {
            let mgr = mgr.clone();
            tokio::task::spawn_blocking(move || {
                mgr.discover(true);
                log::info!("启动发现完成：模组 {} 个", mgr.count());
            });
        }

        runtime::scheduler::spawn_scan(mgr.clone(), scan_interval, &shutdown_rx);

        let served = http::serve(
            mgr,
            Arc::new(cfg),
            &path,
            atport,
            atport_bind,
            shutdown_rx,
        )
        .await;

        // 统一收尾：无论正常退出还是监听失败，都要把 PID / 台账 / 拨号器处理干净。
        runtime::pid::remove(&pid_file);
        let cleanup = tokio::task::spawn_blocking(|| {
            runtime::store::flush_all();
            // 清理限时执行（C-13）：设备被拔掉但 USB 节点尚未消失时，停止拨号器
            // 可能连续等好几轮超时。超时就先退出 —— 下次启动的 `cleanup_stale`
            // 会把残留的拨号进程收尾。
            runtime::dialer::cleanup_all();
        });
        match tokio::time::timeout(Duration::from_secs(5), cleanup).await {
            Ok(Ok(())) => log::info!("退出清理完成"),
            Ok(Err(e)) => log::warn!("退出清理任务异常结束: {e}"),
            Err(_) => log::warn!(
                "退出清理超过 5 秒未完成，直接退出（残留拨号器由下次启动的 cleanup_stale 收尾）"
            ),
        }
        served
    });
    // 退出时丢弃运行时：默认会一直等阻塞池里的任务（半死模组上的 AT 可能还要
    // 几十秒）。给 5 秒收尾预算，超过就放弃 —— 与上面的清理超时同一口径，
    // 保证 procd 的 term_timeout（20s）内一定退出。
    rt.shutdown_timeout(Duration::from_secs(5));
    result
}

/// 建多线程运行时。
///
/// 取值依据（OpenWrt 设备普遍 1~2 核）：
/// - worker = 1..4（超线程/多核机器最多 4），够跑 accept + WS 读写 + 周期任务计时；
/// - 阻塞池上限 48：与 `http::server::MAX_INFLIGHT` 对齐，真正占串口的操作
///   按模组串行，再大只会白占内存；
/// - 栈 512 KiB：musl 上默认 2 MiB × 几十条阻塞线程对小闪存路由器太奢侈。
fn build_runtime() -> Result<tokio::runtime::Runtime> {
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(1, 4);
    log::info!("Tokio 运行时：{workers} 个 worker，阻塞池上限 48");
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(48)
        .thread_keep_alive(Duration::from_secs(30))
        .thread_stack_size(512 * 1024)
        .thread_name("modemd")
        .enable_all()
        .build()
        .map_err(|e| msg(format!("创建 Tokio 运行时失败: {e}")))
}
