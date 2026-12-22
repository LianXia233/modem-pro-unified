//! `POST /api/sms/delete` —— 删一条（`{modem_id, index}`）或全部（`{modem_id, all:true}`）。
//!
//! 短信密码已取消（2026-10-19）；删除是**不可恢复**的，所以参数要卡死：只认数字位置。

use std::collections::HashMap;

use serde_json::json;
use crate::http::Request;

use crate::error::Result;
use crate::http::{request, response, AppState};

use super::modem_by_query;

pub fn handle(mut req: Request, state: &AppState, query: &HashMap<String, String>) -> Result<()> {
    let params = request::merge_form(query, &request::read_body(&mut req));
    if let Some(msg) = crate::http::smsauth::deny(state, &params) {
        return response::fail(req, -1, &msg);
    }
    let Some(modem) = modem_by_query(state, &params) else {
        return response::fail(req, -1, "modem not found");
    };

    let all = request::bool_param(&params, "all", false);
    let result = if all {
        modem.delete_all_sms().map(|_| 0)
    } else {
        let index = params.get("index").cloned().unwrap_or_default();
        modem.delete_sms(&index).map(|_| 1)
    };
    match result {
        Ok(removed) => {
            let mut archive_removed = 0usize;
            if all {
                let key = crate::modem::model::schedule::quota_key(&modem);
                archive_removed = state.sms_archive.clear(&key);
            }
            log::info!(
                "模组 {} 删除短信（all={all}，归档清除 {archive_removed} 条）",
                modem.id
            );
            response::ok(
                req,
                json!({
                    "modem_id": modem.id,
                    "all": all,
                    "removed": removed,
                    "archive_removed": archive_removed
                }),
            )
        }
        Err(e) => response::fail(req, -1, &e.to_string()),
    }
}
