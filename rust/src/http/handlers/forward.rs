//! `/api/forward` 一族：通用 Webhook 转发配置与测试。
//!
//! | 接口 | 作用 |
//! | --- | --- |
//! | `GET /api/forward` | 读配置 + 推送计数 + 最近发送结果（URL query 掩码） |
//! | `POST /api/forward/set` | 改配置（校验后写回 config.toml + 内存覆盖） |
//! | `POST /api/forward/test` | 发送一条测试消息 |

use std::collections::HashMap;

use crate::config::patch;
use crate::error::Result;
use crate::http::{request, response, AppState, Request};

pub fn handle(req: Request, state: &AppState) -> Result<()> {
    response::json_body(req, state.forward.view())
}

pub fn set(mut req: Request, state: &AppState, query: &HashMap<String, String>) -> Result<()> {
    let params = request::merge_form(query, &request::read_body(&mut req));
    let owned: Vec<(String, String)> = params.into_iter().collect();
    let writes = match state.forward.apply_set(&owned) {
        Ok(w) => w,
        Err(e) => return response::fail(req, -1, &e.to_string()),
    };
    for (k, v) in &writes {
        let r = if k == "status_push_minutes" {
            patch::set_raw(&state.config_path, "forward", k, v)
        } else {
            patch::set_string(&state.config_path, "forward", k, v)
        };
        if let Err(e) = r {
            return response::fail(req, -1, &format!("写回配置 {k} 失败: {e}"));
        }
    }
    log::info!("Webhook 转发：配置已更新（{} 项）", writes.len());
    response::json_body(req, state.forward.view())
}

pub fn test(req: Request, state: &AppState) -> Result<()> {
    match state.forward.send_test() {
        Ok(()) => response::ok(req, serde_json::json!({ "sent": true })),
        Err(e) => response::fail(req, -1, &format!("发送失败: {e}")),
    }
}
