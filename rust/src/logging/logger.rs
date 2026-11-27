//! 极简日志器实现。
//!
//! 刻意不用 env_logger / tracing（会把 anstream、windows-sys 等一堆依赖拖进来）。
//! 行为：日志文件打不开时退化为只写 stderr，**不阻断启动**。

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use log::{LevelFilter, Log, Metadata, Record};

use super::time::timestamp;

/// 内存环保留的日志行数（页面 `/api/logs` 在文件不可读时用它兜底）。
const RING_CAP: usize = 512;
/// 日志文件轮转阈值（2 MiB）。OpenWrt 的 flash 寿命经不起无限追加。
const MAX_FILE: u64 = 2 * 1024 * 1024;

fn ring() -> &'static Mutex<VecDeque<String>> {
    static RING: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(VecDeque::with_capacity(RING_CAP)))
}

/// 最近 `n` 行日志（内存环，进程重启即清空）。
///
/// 文件打不开 / 写满轮转中的窗口里，`/api/logs` 用这份快照，
/// 不至于像旧实现那样「日志文件没了就返回空列表」。
pub fn recent(n: usize) -> Vec<String> {
    let g = ring().lock().unwrap_or_else(|e| e.into_inner());
    let start = g.len().saturating_sub(n);
    g.iter().skip(start).cloned().collect()
}

fn push_ring(line: &str) {
    let mut g = ring().lock().unwrap_or_else(|e| e.into_inner());
    if g.len() >= RING_CAP {
        g.pop_front();
    }
    g.push_back(line.to_string());
}

struct SimpleLogger {
    file: Option<Mutex<File>>,
    path: Option<String>,
    /// 已写入的近似字节数（用于轮转判断；启动时用文件实际大小初始化）。
    bytes: AtomicU64,
    level: LevelFilter,
}

impl Log for SimpleLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= self.level
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!("{} {} {}", timestamp(), record.level(), record.args());
        eprintln!("{line}");
        push_ring(&line);
        if let Some(file) = &self.file {
            if let Ok(mut f) = file.lock() {
                let _ = writeln!(f, "{line}");
                let n = (line.len() + 1) as u64;
                let total = self.bytes.fetch_add(n, Ordering::Relaxed) + n;
                if total > MAX_FILE {
                    // 锁外轮转：rename 后再以截断方式重开
                    drop(f);
                    self.rotate();
                }
            }
        }
    }

    fn flush(&self) {
        if let Some(file) = &self.file {
            if let Ok(mut f) = file.lock() {
                let _ = f.flush();
            }
        }
    }
}

impl SimpleLogger {
    /// 轮转日志文件：`<path>` → `<path>.1`（覆盖旧的），然后截断重开。
    fn rotate(&self) {
        let (Some(path), Some(file)) = (&self.path, &self.file) else {
            return;
        };
        let bak = format!("{path}.1");
        let _ = std::fs::rename(path, &bak);
        if let Ok(new) = OpenOptions::new().create(true).append(true).open(path) {
            if let Ok(mut g) = file.lock() {
                *g = new;
            }
            self.bytes.store(0, Ordering::Relaxed);
        }
    }
}

/// 把 "debug"/"warn"/... 映射成 LevelFilter；认不出用 info。
pub fn parse_level(s: &str) -> LevelFilter {
    match s.trim().to_ascii_lowercase().as_str() {
        "trace" => LevelFilter::Trace,
        "debug" => LevelFilter::Debug,
        "warn" | "warning" => LevelFilter::Warn,
        "error" => LevelFilter::Error,
        "off" => LevelFilter::Off,
        _ => LevelFilter::Info,
    }
}

/// 初始化全局日志器。log_file 打不开时只写 stderr。
pub fn init(log_file: &str, level: &str) {
    let path = if log_file.trim().is_empty() {
        None
    } else {
        Some(log_file.to_string())
    };
    let file = path.as_deref().and_then(|p| {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .ok()
            .map(Mutex::new)
    });
    let bytes = path
        .as_deref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    let filter = parse_level(level);
    // set_boxed_logger 只能成功一次；失败（重复调用）也不致命。
    let _ = log::set_boxed_logger(Box::new(SimpleLogger {
        file,
        path,
        bytes: AtomicU64::new(bytes),
        level: filter,
    }));
    log::set_max_level(filter);
}

#[cfg(test)]
mod tests {
    use super::{parse_level, push_ring, recent, RING_CAP};
    use log::LevelFilter;

    #[test]
    fn ring_is_bounded_and_returns_tail() {
        for i in 0..(RING_CAP + 10) {
            push_ring(&format!("line {i}"));
        }
        let got = recent(RING_CAP + 100);
        assert_eq!(got.len(), RING_CAP, "内存环必须有上界");
        assert_eq!(got.last().unwrap(), &format!("line {}", RING_CAP + 9));
        assert_eq!(recent(3).len(), 3);
    }

    #[test]
    fn level_mapping() {
        assert_eq!(parse_level("DEBUG"), LevelFilter::Debug);
        assert_eq!(parse_level(" warning "), LevelFilter::Warn);
        assert_eq!(parse_level("nonsense"), LevelFilter::Info);
    }
}
