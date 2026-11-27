//! `GET /api/airplane?modem_id=N` —— 飞行模式状态。

use std::collections::HashMap;

use crate::http::Request;

use crate::error::Result;
use crate::http::{response, AppState};

use super::modem_by_query;

pub fn handle(req: Request, state: &AppState, query: &HashMap<String, String>) -> Result<()> {
    let Some(modem) = modem_by_query(state, query) else {
        return response::fail(req, -1, "modem not found");
    };
    response::ok(req, serde_json::to_value(modem.airplane())?)
}
