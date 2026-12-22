//! `POST /api/sms/send` —— 发一条短信（`{modem_id, phone, content}`）。
//!
//! 短信密码已取消（2026-10-19）；中文 / emoji 自动走 UCS2，
//! 超长内容由后端分段发出（见 `model/sms.rs::split_content`）。

use std::collections::HashMap;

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
    let phone = params.get("phone").cloned().unwrap_or_default();
    let content = params.get("content").cloned().unwrap_or_default();
    if phone.trim().is_empty() || content.trim().is_empty() {
        return response::fail(req, -1, "收件号码与短信内容都不能为空");
    }
    match modem.send_sms(&phone, &content) {
        Ok(r) => {
            log::info!("模组 {} 发出短信至 {}（{} 段）", modem.id, r.phone, r.parts);
            // 模组不保存已发送短信：成功后写本地归档，失败不写（避免把没发出的也当已发）
            let key = crate::modem::model::schedule::quota_key(&modem);
            let ts = crate::modem::model::format_archive_timestamp(
                crate::logging::unix_now(),
                crate::logging::tz_offset_secs(),
            );
            state.sms_archive.add(
                &key,
                &r.phone,
                content.trim(),
                &ts,
                r.parts,
                r.ucs2,
            );
            response::ok(req, serde_json::to_value(r)?)
        }
        Err(e) => response::fail(req, -1, &e.to_string()),
    }
}
