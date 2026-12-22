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
        if let Err(e) = patch::set_string(&state.config_path, "qq", k, v) {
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
