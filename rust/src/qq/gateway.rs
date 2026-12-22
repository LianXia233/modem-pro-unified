//! QQ 机器人官方网关（WebSocket）客户端：维持长连接、自动绑定目标、并提供
//! **被动回复**上下文（QQ 平台已停止 API v2 主动消息推送，所有发送必须带
//! 最近入站消息的 `msg_id`）。
//!
//! 协议流程（v2）：`GET /gateway` → wss 建连 → Hello(op=10，取心跳间隔) →
//! Identify(op=2) → READY(op=0) → 周期心跳(op=1，带最近序号)。收到消息事件后
//! 记录 `msg_id`，可回复「状态 / 流量 / 短信 / 帮助」；后台新短信在无窗口时
//! 进入待发队列，用户下次发消息时自动补发。

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::time::Instant as TokioInstant;
use tokio_tungstenite::tungstenite::Message;

use crate::http::{loops, AppState};

const RECONNECT_MIN_SECS: u64 = 5;
const RECONNECT_MAX_SECS: u64 = 60;
const INTENT_GROUP_AND_C2C: u64 = 1 << 25;
const INTENT_GUILD_AND_DIRECT: u64 = (1 << 9) | (1 << 12) | (1 << 30);

/// 启动网关循环（在 `http::serve` 里、`AppState` 装配后调用一次）。
pub fn spawn(state: Arc<AppState>, shutdown: watch::Receiver<bool>) {
    tokio::spawn(async move {
        run(state, shutdown).await;
    });
}

async fn run(state: Arc<AppState>, mut shutdown: watch::Receiver<bool>) {
    let mut backoff = RECONNECT_MIN_SECS;
    loop {
        if *shutdown.borrow() {
            state.qq.set_gateway_status("stopped", "");
            return;
        }
        if state.qq.gateway_credentials().is_none() {
            state.qq.set_gateway_status("disabled", "");
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(15)) => continue,
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        state.qq.set_gateway_status("stopped", "");
                        return;
                    }
                    continue;
                }
            }
        }
        state.qq.set_gateway_status("connecting", "");
        match connect_once(&state, &mut shutdown).await {
            Ok(()) => {
                backoff = RECONNECT_MIN_SECS;
            }
            Err(e) => {
                log::warn!("QQ 网关连接中断: {e}");
                state.qq.set_gateway_status("error", &e);
            }
        }
        if *shutdown.borrow() {
            state.qq.set_gateway_status("stopped", "");
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(backoff)) => {
                backoff = (backoff * 2).min(RECONNECT_MAX_SECS);
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    state.qq.set_gateway_status("stopped", "");
                    return;
                }
            }
        }
    }
}

async fn connect_once(
    state: &Arc<AppState>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let st = state.clone();
    let token = tokio::task::spawn_blocking(move || st.qq.access_token())
        .await
        .map_err(|e| format!("取 token 任务失败: {e}"))?
        .map_err(|e| format!("取 access_token 失败: {e}"))?;
    let st = state.clone();
    let token_for_url = token.clone();
    let gateway_url = tokio::task::spawn_blocking(move || fetch_gateway_url(st.qq.api_base(), &token_for_url))
        .await
        .map_err(|e| format!("取网关地址任务失败: {e}"))??;

    let (ws, _resp) = tokio_tungstenite::connect_async(gateway_url.as_str())
        .await
        .map_err(|e| format!("连接 QQ 网关失败: {e}"))?;
    let (mut write, mut read) = ws.split();

    let mut last_seq: Option<u64> = None;
    let mut hb_duration = Duration::from_millis(30_000);
    let mut last_hb = TokioInstant::now();
    let mut identified = false;

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                let _ = write.send(Message::Close(None)).await;
                return Ok(());
            }
            _ = tokio::time::sleep(Duration::from_secs(5)) => {
                if state.qq.gateway_credentials().is_none() {
                    let _ = write.send(Message::Close(None)).await;
                    return Err("QQ 机器人已停用".into());
                }
            }
            _ = tokio::time::sleep_until(last_hb + hb_duration), if identified => {
                let frame = json!({"op": 1, "d": last_seq});
                if write.send(Message::Text(frame.to_string().into())).await.is_err() {
                    return Err("发送心跳失败".into());
                }
                last_hb = TokioInstant::now();
            }
            msg = read.next() => {
                let msg = match msg {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => return Err(format!("网关读取失败: {e}")),
                    None => return Err("网关连接已关闭".into()),
                };
                let frame: Value = match msg {
                    Message::Text(t) => match serde_json::from_str(t.as_str()) {
                        Ok(v) => v,
                        Err(e) => {
                            log::warn!("QQ 网关: 忽略无法解析的文本帧: {e}");
                            continue;
                        }
                    },
                    Message::Ping(p) => {
                        let _ = write.send(Message::Pong(p)).await;
                        continue;
                    }
                    Message::Close(c) => return Err(format!("QQ 网关主动断开: {c:?}")),
                    _ => continue,
                };
                if let Some(s) = frame.get("s").and_then(|v| v.as_u64()) {
                    last_seq = Some(s);
                }
                let op = frame.get("op").and_then(|v| v.as_u64()).unwrap_or(0);
                let d = frame.get("d").cloned().unwrap_or(Value::Null);
                match op {
                    10 => {
                        if let Some(ms) = d.get("heartbeat_interval").and_then(|v| v.as_u64()) {
                            hb_duration = Duration::from_millis(ms.max(1000));
                        }
                        let identify = json!({
                            "op": 2,
                            "d": {
                                "token": format!("QQBot {token}"),
                                "intents": intents_for_target(&state.qq.target_type()),
                                "shard": [0, 1],
                            }
                        });
                        if write.send(Message::Text(identify.to_string().into())).await.is_err() {
                            return Err("发送 Identify 失败".into());
                        }
                        identified = true;
                        last_hb = TokioInstant::now();
                    }
                    11 => {}
                    7 => return Err("网关要求重连（op=7）".into()),
                    9 => return Err("网关会话无效（op=9）".into()),
                    0 => {
                        let t = frame.get("t").and_then(|v| v.as_str()).unwrap_or("");
                        if t == "READY" {
                            state.qq.set_gateway_status("online", "");
                            log::info!("QQ 网关已上线（被动回复模式）");
                            continue;
                        }
                        if t.is_empty() {
                            continue;
                        }
                        handle_event(state, t, &d).await;
                    }
                    _ => {}
                }
            }
        }
    }
}

fn intents_for_target(target_type: &str) -> u64 {
    if super::parse_target_type(target_type) == "channel" {
        INTENT_GUILD_AND_DIRECT
    } else {
        INTENT_GROUP_AND_C2C
    }
}

fn fetch_gateway_url(api_base: &str, token: &str) -> Result<String, String> {
    let url = format!("{}/gateway", api_base.trim_end_matches('/'));
    let headers = [("Authorization", format!("QQBot {token}"))];
    let raw = crate::wechat::transport::get_with_headers(&url, &headers, 10)
        .map_err(|e| e.to_string())?;
    parse_gateway_response(&raw)
}

/// 解析 `GET /gateway` 响应，只接受 `wss://` 地址。
pub(crate) fn parse_gateway_response(raw: &str) -> Result<String, String> {
    let v: Value = serde_json::from_str(raw).map_err(|e| format!("网关响应不是 JSON: {e}"))?;
    v.get("url")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| s.starts_with("wss://"))
        .ok_or_else(|| format!("网关响应缺少有效 wss 地址: {raw}"))
}

/// 从网关事件里取出 `(目标类型, 目标 ID, msg_id, 内容)`。
pub(crate) fn parse_event(event_type: &str, d: &Value) -> Option<(String, String, String, String)> {
    let msg_id = d.get("id").and_then(|v| v.as_str())?.trim().to_string();
    if msg_id.is_empty() {
        return None;
    }
    let content = d
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    match event_type {
        "C2C_MESSAGE_CREATE" => {
            let id = d.pointer("/author/user_openid").and_then(|v| v.as_str())?;
            Some(("c2c".into(), id.to_string(), msg_id, content))
        }
        "GROUP_AT_MESSAGE_CREATE" | "GROUP_MESSAGE_CREATE" => {
            let id = d.get("group_openid").and_then(|v| v.as_str())?;
            Some(("group".into(), id.to_string(), msg_id, content))
        }
        "AT_MESSAGE_CREATE" | "DIRECT_MESSAGE_CREATE" => {
            let id = d.get("channel_id").and_then(|v| v.as_str())?;
            Some(("channel".into(), id.to_string(), msg_id, content))
        }
        _ => None,
    }
}

async fn handle_event(state: &Arc<AppState>, event_type: &str, d: &Value) {
    if state.qq.gateway_credentials().is_none() {
        return;
    }
    let Some((et, tid, msg_id, content)) = parse_event(event_type, d) else {
        return;
    };
    state.qq.note_gateway_event();

    let cfg_type = super::parse_target_type(&state.qq.target_type()).to_string();
    let cfg_id = state.qq.target_id();
    if cfg_type == "bind" {
        let writes = state.qq.bind_target(&et, &tid);
        let path = state.config_path.clone();
        let tid_log = tid.clone();
        let _ = tokio::task::spawn_blocking(move || -> crate::error::Result<()> {
            for (k, v) in &writes {
                crate::config::patch::set_string(&path, "qq", k, v)?;
            }
            Ok(())
        })
        .await;
        log::info!("QQ 机器人已自动绑定目标：{et} / {tid_log}");
    } else if cfg_type != et || cfg_id != tid {
        return;
    }

    state.qq.record_inbound(&et, &tid, &msg_id);
    let cmd = normalize_command(&content);
    match cmd.as_str() {
        "状态" | "status" | "查询状态" => {
            let (plain, md) = build_status_text(state).await;
            let sent = qq_send_passive(state, md, plain, false).await;
            if let Err(e) = sent {
                log::warn!("QQ 命令「状态」回复失败: {e}");
            }
            flush_pending(state).await;
        }
        "流量" | "usage" | "查询流量" => {
            let (plain, md) = build_traffic_text(state).await;
            if let Err(e) = qq_send_passive(state, md, plain, false).await {
                log::warn!("QQ 命令「流量」回复失败: {e}");
            }
            flush_pending(state).await;
        }
        "短信" | "sms" | "待发" => {
            let pending = state.qq.pending_count();
            if pending > 0 {
                let n = flush_pending(state).await;
                log::info!("QQ 命令「短信」补发待发提醒 {n} 条");
            } else {
                let plain = "当前没有待推送的短信提醒。".to_string();
                let md = "## 短信提醒\n当前没有待推送的短信提醒。".to_string();
                let _ = qq_send_passive(state, md, plain, false).await;
            }
        }
        "帮助" | "help" | "菜单" => {
            let plain = "modemd QQ 机器人（被动回复模式）\n可用指令：\n· 状态：查看模组网络/信号/短信摘要\n· 流量：查看当前速率与累计流量\n· 短信：补发排队中的新短信提醒\n· 帮助：显示本菜单".to_string();
            let md = "## modemd QQ 机器人\n可用指令：\n- **状态**：查看模组网络 / 信号 / 短信摘要\n- **流量**：查看当前速率与累计流量\n- **短信**：补发排队中的新短信提醒\n- **帮助**：显示本菜单".to_string();
            let _ = qq_send_passive(state, md, plain, false).await;
        }
        _ => {
            // 任意消息都刷新被动回复窗口，并顺便补发排队的短信提醒
            flush_pending(state).await;
        }
    }
}

fn normalize_command(content: &str) -> String {
    content
        .split_whitespace()
        .filter(|tok| !tok.starts_with("<@"))
        .collect::<Vec<_>>()
        .join(" ")
        .trim_start_matches(['/', '／', '!', '！'])
        .trim()
        .to_ascii_lowercase()
}

async fn qq_send_passive(
    state: &Arc<AppState>,
    md: String,
    plain: String,
    throttled: bool,
) -> Result<(), String> {
    let st = state.clone();
    tokio::task::spawn_blocking(move || st.qq.send_text_message(&md, &plain, throttled))
        .await
        .map_err(|e| format!("发送任务失败: {e}"))?
        .map_err(|e| e.to_string())
}

async fn flush_pending(state: &Arc<AppState>) -> usize {
    let st = state.clone();
    tokio::task::spawn_blocking(move || st.qq.flush_pending())
        .await
        .unwrap_or(0)
}

async fn build_status_text(state: &Arc<AppState>) -> (String, String) {
    let st = state.clone();
    tokio::task::spawn_blocking(move || {
        let Some(modem) = st.mgr.all().into_iter().find(|m| m.is_running()) else {
            return (
                "当前没有运行中的模组。".to_string(),
                "## 模组状态\n当前没有运行中的模组。".to_string(),
            );
        };
        loops::render_status_summary(&st, &modem)
    })
    .await
    .unwrap_or_else(|e| {
        let msg = format!("状态查询失败: {e}");
        (msg.clone(), format!("## 模组状态\n{msg}"))
    })
}

async fn build_traffic_text(state: &Arc<AppState>) -> (String, String) {
    let st = state.clone();
    tokio::task::spawn_blocking(move || {
        let Some(modem) = st.mgr.all().into_iter().find(|m| m.is_running()) else {
            return (
                "当前没有运行中的模组。".to_string(),
                "## 流量\n当前没有运行中的模组。".to_string(),
            );
        };
        let v = st.ifstat.view_for(modem.id);
        if !v.supported {
            return (
                "尚未采集到流量数据（接口未就绪）。".to_string(),
                "## 流量\n尚未采集到流量数据（接口未就绪）。".to_string(),
            );
        }
        let plain = format!(
            "模组 {} 流量\n接口：{}\n下行：{}/s · 上行：{}/s\n本次累计：↓ {} / ↑ {}",
            modem.id, v.iface, v.down_text, v.up_text, v.session_recv, v.session_sent
        );
        let md = format!(
            "## 模组 {} 流量\n- **接口**：{}\n- **实时速率**：↓ {} /s · ↑ {} /s\n- **本次累计**：↓ {} / ↑ {}",
            modem.id, v.iface, v.down_text, v.up_text, v.session_recv, v.session_sent
        );
        (plain, md)
    })
    .await
    .unwrap_or_else(|e| {
        let msg = format!("流量查询失败: {e}");
        (msg.clone(), format!("## 流量\n{msg}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_supported_event_types() {
        let c2c = json!({"id":"m1","content":"状态","author":{"user_openid":"U1"}});
        assert_eq!(
            parse_event("C2C_MESSAGE_CREATE", &c2c),
            Some(("c2c".into(), "U1".into(), "m1".into(), "状态".into()))
        );
        let group = json!({"id":"m2","content":" 流量 ","group_openid":"G1"});
        assert_eq!(
            parse_event("GROUP_AT_MESSAGE_CREATE", &group),
            Some(("group".into(), "G1".into(), "m2".into(), " 流量 ".into()))
        );
        let channel = json!({"id":"m3","content":"帮助","channel_id":"C1"});
        assert_eq!(
            parse_event("AT_MESSAGE_CREATE", &channel),
            Some(("channel".into(), "C1".into(), "m3".into(), "帮助".into()))
        );
        assert!(parse_event("UNKNOWN", &c2c).is_none());
        assert!(parse_event("C2C_MESSAGE_CREATE", &json!({"content":"x"})).is_none());
    }

    #[test]
    fn normalize_command_strips_mentions_and_slashes() {
        assert_eq!(normalize_command("<@!123> 状态"), "状态");
        assert_eq!(normalize_command("/Status"), "status");
        assert_eq!(normalize_command("  ！！帮助 "), "帮助");
        assert_eq!(normalize_command("hi there"), "hi there");
    }

    #[test]
    fn intents_depend_on_target_type() {
        assert_eq!(intents_for_target("group"), INTENT_GROUP_AND_C2C);
        assert_eq!(intents_for_target("c2c"), INTENT_GROUP_AND_C2C);
        assert_eq!(intents_for_target("bind"), INTENT_GROUP_AND_C2C);
        assert_eq!(intents_for_target("channel"), INTENT_GUILD_AND_DIRECT);
    }

    #[test]
    fn gateway_response_must_contain_wss_url() {
        assert_eq!(
            parse_gateway_response(r#"{"url":"wss://api.sgroup.qq.com/websocket"}"#).unwrap(),
            "wss://api.sgroup.qq.com/websocket"
        );
        assert!(parse_gateway_response(r#"{"url":"ws://insecure"}"#).is_err());
        assert!(parse_gateway_response("not json").is_err());
    }
}
