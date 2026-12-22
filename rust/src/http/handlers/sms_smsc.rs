//! `GET/POST /api/sms/smsc` —— 读取 / 设置短信中心号码（`AT+CSCA?` / `AT+CSCA=…`）。
//!
//! 受短信锁保护：改短信中心会影响所有短信路由，与读取短信同级敏感。

use std::collections::HashMap;

use crate::error::Result;
use crate::http::{request, response, AppState, Request};

use super::modem_by_query;

pub fn get(req: Request, state: &AppState, query: &HashMap<String, String>) -> Result<()> {
    if let Some(msg) = crate::http::smsauth::deny(state, query) {
        return response::fail(req, -1, &msg);
    }
    let Some(modem) = modem_by_query(state, query) else {
        return response::fail(req, -1, "modem not found");
    };
    match modem.query_smsc() {
        Ok(c) => response::ok(req, serde_json::to_value(c)?),
        Err(e) => response::fail(req, -1, &e.to_string()),
    }
}

pub fn set(mut req: Request, state: &AppState, query: &HashMap<String, String>) -> Result<()> {
    let params = request::merge_form(query, &request::read_body(&mut req));
    if let Some(msg) = crate::http::smsauth::deny(state, &params) {
        return response::fail(req, -1, &msg);
    }
    let Some(modem) = modem_by_query(state, &params) else {
        return response::fail(req, -1, "modem not found");
    };
    let number = params
        .get("number")
        .or_else(|| params.get("smsc"))
        .cloned()
        .unwrap_or_default();
    let smsc_type = params
        .get("smsc_type")
        .or_else(|| params.get("type"))
        .and_then(|v| v.trim().parse::<i32>().ok())
        .unwrap_or(145);
    match modem.set_smsc(&number, smsc_type) {
        Ok(c) => {
            log::info!(
                "模组 {} 设置短信中心 {}（type={}）",
                modem.id,
                c.number,
                c.smsc_type
            );
            response::ok(req, serde_json::to_value(c)?)
        }
        Err(e) => response::fail(req, -1, &e.to_string()),
    }
}
