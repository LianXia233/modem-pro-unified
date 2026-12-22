//! `/api/qq` 一族：QQ 机器人官方 API v2 推送配置与测试。
//!
//! | 接口 | 作用 |
//! | --- | --- |
//! | `GET /api/qq` | 读配置（AppSecret 仅回是否已设置）+ 推送计数 + 最近结果 |
//! | `POST /api/qq/set` | 校验后写回 config.toml + 运行期覆盖 |
//! | `POST /api/qq/test` | 发送一条测试消息 |

use std::collections::HashMap;

use crate::config::patch;
use crate::error::Result;
use crate::http::{request, response, AppState, Request};

pub fn handle(req: Request, state: &AppState) -> Result<()> {
    response::json_body(req, state.qq.view())
}

pub fn set(mut req: Request, state: &AppState, query: &HashMap<String, String>) -> Result<()> {
    let params = request::merge_form(query, &request::read_body(&mut req));
    let owned: Vec<(String, String)> = params.into_iter().collect();
    let writes = match state.qq.apply_set(&owned) {
        Ok(w) => w,
        Err(e) => return response::fail(req, -1, &e.to_string()),
    };
    for (k, v) in &writes {
        if let Err(e) = write_setting(&state.config_path, k, v) {
            return response::fail(req, -1, &format!("写回配置 {k} 失败: {e}"));
        }
    }
    log::info!("QQ 机器人推送：配置已更新（{} 项）", writes.len());
    response::json_body(req, state.qq.view())
}

pub fn test(req: Request, state: &AppState) -> Result<()> {
    match state.qq.send_test() {
        Ok(()) => response::ok(req, serde_json::json!({ "sent": true })),
        Err(e) => response::fail(req, -1, &format!("发送失败: {e}")),
    }
}

/// `[qq]` 里既有字符串也有布尔/整数：后者必须用 `set_raw` 写裸 TOML 值，
/// 否则 `set_string` 会把 `true` / `30` 写成带引号的字符串，重启加载即类型错误。
fn write_setting(path: &str, key: &str, value: &str) -> crate::error::Result<()> {
    match key {
        "enabled" | "max_per_minute" | "status_push_minutes" => {
            patch::set_raw(path, "qq", key, value)
        }
        _ => patch::set_string(path, "qq", key, value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qq_settings_are_persisted_as_typed_toml() {
        let dir = std::env::temp_dir().join(format!("modemd-qq-handler-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");
        std::fs::write(&path, "[qq]\nenabled = false\nmax_per_minute = 20\nstatus_push_minutes = 0\n").unwrap();
        let path_s = path.to_string_lossy().to_string();

        write_setting(&path_s, "enabled", "true").unwrap();
        write_setting(&path_s, "max_per_minute", "30").unwrap();
        write_setting(&path_s, "status_push_minutes", "15").unwrap();
        write_setting(&path_s, "target_id", "OPENID").unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("enabled = true"), "{text}");
        assert!(!text.contains("enabled = \"true\""), "布尔值不能被加引号: {text}");
        let cfg: crate::config::Config = toml::from_str(&text).expect("写回后的配置必须能按 Config 解析");
        assert!(cfg.qq.enabled);
        assert_eq!(cfg.qq.max_per_minute, 30);
        assert_eq!(cfg.qq.status_push_minutes, 15);
        assert_eq!(cfg.qq.target_id, "OPENID");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
