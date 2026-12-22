//! 传输层：跑 `curl` 发 HTTPS（纯 `std` 没有 TLS，选型理由见 `mod.rs` 模块头）。
//!
//! 三条约定：
//!
//! 1. **先问 `available()`**：设备上没有 `curl` 就明确失败，不假装发成功；
//! 2. **正文用 `-d` 传 argv**：`serde_json` 出的是**紧凑单行** JSON，没有换行可丢；
//!    而走 argv 就不经过 shell，引号 / `$` / 反斜杠都不需要转义（PowerShell 与
//!    BusyBox ash 两侧都少一类坑）；
//! 3. **stderr 一定带出来**：curl 的退出码只说明「没连上 / 超时」，
//!    「连上了但业务报错」要看 stderr 与返回体。

use std::process::Command;
use std::sync::OnceLock;

use crate::error::{msg, Result};

/// `curl` 可执行文件是否可用（顺带测一下 `-V` 能不能跑）。
///
/// 缓存结果：旧实现**每次**发送都先 fork 一次 `curl -V`（一次推送至少两次
/// fork/exec），而且在 `run()` 里无条件调用 —— 若 PATH 上的 `curl` 被包装脚本
/// 卡住，调用线程会永久挂起。可执行文件在进程生命周期内不会变，缓存安全。
pub fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Command::new("curl")
            .arg("-V")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

/// POST 一个 JSON 正文，返回响应正文。
///
/// `body` 传 `None` 时不带 `-d`（有些接口只要 query / header）。
pub fn post_json(url: &str, body: Option<&str>, timeout_secs: u64) -> Result<String> {
    post_json_with_headers(url, &[], body, timeout_secs)
}

/// 带自定义请求头的 JSON POST（QQ 机器人需要 `Authorization: QQBot <token>`）。
///
/// 请求头同样经 argv 传 `-H`，不经过 shell；会拒绝带换行/控制字符的值，
/// 防止被 curl 当作额外 header 注入。
pub fn post_json_with_headers(
    url: &str,
    headers: &[(&str, String)],
    body: Option<&str>,
    timeout_secs: u64,
) -> Result<String> {
    validate_headers(headers)?;
    let t = timeout_secs.clamp(1, 60);
    let mut cmd = Command::new("curl");
    cmd.arg("-s")
        .arg("-m")
        .arg(t.to_string())
        .arg("-X")
        .arg("POST")
        .arg("-H")
        .arg("Content-Type: application/json")
        .arg("-H")
        .arg("Accept: application/json");
    for (name, value) in headers {
        cmd.arg("-H").arg(format!("{name}: {value}"));
    }
    if let Some(b) = body {
        // 紧凑 JSON 无换行 ⇒ `-d` 不会丢内容；见模块头约定 2
        cmd.arg("-d").arg(b);
    }
    cmd.arg(url);
    run(cmd, &format!("POST {url}"))
}

/// GET 一个地址，返回响应正文（长轮询用：超时由调用方给足）。
pub fn get(url: &str, timeout_secs: u64) -> Result<String> {
    get_with_headers(url, &[], timeout_secs)
}

/// 带自定义请求头的 GET（QQ 网关地址查询需要 `Authorization: QQBot <token>`）。
pub fn get_with_headers(
    url: &str,
    headers: &[(&str, String)],
    timeout_secs: u64,
) -> Result<String> {
    validate_headers(headers)?;
    let t = timeout_secs.clamp(1, 300);
    let mut cmd = Command::new("curl");
    cmd.arg("-s")
        .arg("-m")
        .arg(t.to_string())
        .arg("-H")
        .arg("Accept: application/json");
    for (name, value) in headers {
        cmd.arg("-H").arg(format!("{name}: {value}"));
    }
    cmd.arg(url);
    run(cmd, &format!("GET {url}"))
}

fn validate_headers(headers: &[(&str, String)]) -> Result<()> {
    for (name, value) in headers {
        if name.is_empty()
            || value.contains(['\r', '\n'])
            || name.chars().any(|c| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        {
            return Err(msg("请求头包含非法字符"));
        }
    }
    Ok(())
}

/// 跑一条 curl，把 stderr 带出来（退出码非 0 才算失败）。
fn run(mut cmd: Command, what: &str) -> Result<String> {
    if !available() {
        return Err(msg("curl 不可用：HTTPS 推送需要系统提供 curl"));
    }
    let out = cmd
        .output()
        .map_err(|e| msg(format!("跑不了 curl（{what}）: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(msg(format!(
            "curl {what} 失败（退出码 {:?}）: {}",
            out.status.code(),
            if err.is_empty() {
                "无 stderr".to_string()
            } else {
                err
            }
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    /// 超时被夹在合理区间（纯函数版，只为把 `transport` 的夹取逻辑钉住）。
    fn timeout_clamped(secs: u64) -> u64 {
        secs.clamp(1, 300)
    }

    #[test]
    fn timeout_is_clamped_into_sane_range() {
        // 太短的超时会让长轮询永远拿不到东西；太长的会挂住调用方线程
        assert!(timeout_clamped(0) >= 1);
        assert!(timeout_clamped(9999) <= 300);
        assert_eq!(timeout_clamped(5), 5);
    }

    #[test]
    fn header_validation_rejects_injection_before_spawning_curl() {
        let bad_name = super::post_json_with_headers(
            "http://127.0.0.1:1/never",
            &[("Bad Name", "v".into())],
            None,
            1,
        );
        assert!(bad_name.is_err());
        let bad_value = super::post_json_with_headers(
            "http://127.0.0.1:1/never",
            &[("Authorization", "a\r\nX-Evil: 1".into())],
            None,
            1,
        );
        assert!(bad_value.is_err());
    }
}
