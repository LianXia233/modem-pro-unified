//! `POST /api/sms/archive_delete` —— 删一条本地发件归档（`{modem_id, id}`）
//! 或清空该模组全部归档（`{modem_id, all:true}`）。
//!
//! 归档不在模组存储区里，`/api/sms/delete` 只认短信位置 index，因此单独开这个
//! 接口；同样受短信锁保护（发件内容同样敏感）。

use std::collections::HashMap;

use serde_json::json;

use crate::error::Result;
use crate::http::{request, response, AppState, Request};

use super::modem_by_query;

pub fn handle(mut req: Request, state: &AppState, query: &HashMap<String, String>) -> Result<()> {
    let params = request::merge_form(query, &request::read_body(&mut req));
    if let Some(msg) = crate::http::smsauth::deny(state, &params) {
        return response::fail(req, -1, &msg);
    }
    let Some(modem) = modem_by_query(state, &params) else {
        return response::fail(req, -1, "modem not found");
    };
    let key = crate::modem::model::schedule::quota_key(&modem);
    let all = request::bool_param(&params, "all", false);
    let removed = if all {
        state.sms_archive.clear(&key)
    } else {
        let id = params.get("id").cloned().unwrap_or_default();
        if id.trim().is_empty() {
            return response::fail(req, -1, "缺少归档记录 id");
        }
        usize::from(state.sms_archive.delete(&key, id.trim()))
    };
    log::info!("模组 {} 删除发件归档（all={all}，{removed} 条）", modem.id);
    response::ok(
        req,
        json!({ "modem_id": modem.id, "all": all, "removed": removed }),
    )
}
