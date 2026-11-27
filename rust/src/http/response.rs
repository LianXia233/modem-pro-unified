//! 统一 JSON 响应：`{"code":<i64>,"data":<any>,"msg":"<string>"}`。
//!
//! 约定与前端契约一致：`code == 0` 表示成功，非 0 表示失败；`data` 为载荷。
//!
//! 响应对象先构造、再由连接任务写回（见 [`super::proto`]）：这里只负责把
//! 「状态码 + JSON 信封 + 头」装进 [`Response`]，不碰 socket，因此 handler
//! 在阻塞线程里调用它没有任何 IO 阻塞。

use serde_json::{json, Value};

use super::proto::{Header, Request, Response, StatusCode};
use crate::error::Result;

const CONTENT_TYPE: &[u8] = b"application/json; charset=utf-8";

/// 成功（code=0）。
pub fn ok(req: Request, data: Value) -> Result<()> {
    write(req, 200, 0, data, "ok")
}

/// 成功但带自定义 msg（如能力探测的说明文案）。
pub fn ok_msg(req: Request, data: Value, msg: &str) -> Result<()> {
    write(req, 200, 0, data, msg)
}

/// 失败（code != 0，HTTP 200；与前端既有约定一致）。
pub fn fail(req: Request, code: i64, message: &str) -> Result<()> {
    write(req, 200, code, Value::Null, message)
}

/// 失败但带 data（HTTP 200；如拨号失败时把「卡在哪一步」的状态带回去给页面）。
pub fn fail_data(req: Request, code: i64, data: Value, message: &str) -> Result<()> {
    write(req, 200, code, data, message)
}

/// 失败并指定 HTTP 状态码（如 401）。
pub fn fail_status(req: Request, status: u16, code: i64, message: &str) -> Result<()> {
    write(req, status, code, Value::Null, message)
}

/// 失败并指定 HTTP 状态码与 `data`（如短信闸门的 `{"locked":true,"required":true}`）。
pub fn fail_status_data(
    req: Request,
    status: u16,
    code: i64,
    data: Value,
    message: &str,
) -> Result<()> {
    write(req, status, code, data, message)
}

/// 序列化并回成功；序列化失败时回错误信封而不是把错误抛给网关层。
///
/// ## 为什么必须走这里
///
/// handler 拿到的是 `Request` 的所有权：一旦它带着 `Err` 返回，`Request` 已经被
/// drop，连接层再也写不了任何字节 —— 客户端只会看到 500（由连接任务兜底），
/// 排障时连一句原因都拿不到。凡是 handler 里原本写 `serde_json::to_value(x)?`
/// 的地方，一律改成 `response::json_body(req, x)`，把失败变成信封里的 `msg`。
pub fn json_body(req: Request, value: impl serde::Serialize) -> Result<()> {
    match serde_json::to_value(value) {
        Ok(j) => ok(req, j),
        Err(e) => fail(req, -1, &format!("序列化响应失败：{e}")),
    }
}

/// 序列化成 `Value`（**不碰 Request**）。
///
/// 用在「结果还要先塞进缓存、再回响应」的 handler 上：因为 `Request` 是一次性的，
/// 只能先在不消耗它的前提下把数据准备好，再决定回成功还是回失败。
/// 调用方拿到 `Err` 时，`req` 还活着，可以自己 [`fail`]。
pub fn to_value<T: serde::Serialize>(value: T) -> std::result::Result<Value, String> {
    serde_json::to_value(value).map_err(|e| format!("序列化响应失败：{e}"))
}

/// 429 + `Retry-After`（登录失败限流）。
pub fn too_many_requests(req: Request, retry_after: u64, message: &str) -> Result<()> {
    let body = json!({ "code": -1, "data": null, "msg": message }).to_string();
    let response = Response::from_string(body)
        .with_status_code(StatusCode(429))
        .with_header(content_type())
        .with_header(no_cache())
        .with_header(Header::new("Retry-After", retry_after.to_string()));
    req.respond(response)
}

/// 成功并下发一个 Set-Cookie（登录用）。
pub fn with_cookie(req: Request, data: Value, cookie: &str) -> Result<()> {
    let body = json!({ "code": 0, "data": data, "msg": "ok" }).to_string();
    let response = Response::from_string(body)
        .with_status_code(StatusCode(200))
        .with_header(content_type())
        .with_header(no_cache())
        .with_header(set_cookie(cookie));
    req.respond(response)
}

fn write(req: Request, status: u16, code: i64, data: Value, msg: &str) -> Result<()> {
    let body = json!({ "code": code, "data": data, "msg": msg }).to_string();
    let response = Response::from_string(body)
        .with_status_code(StatusCode(status))
        .with_header(content_type())
        .with_header(no_cache());
    req.respond(response)
}

/// 禁止缓存的响应头（API 一律不缓存）。
pub fn no_cache() -> Header {
    Header::new("Cache-Control", "no-store")
}

fn content_type() -> Header {
    Header::from_bytes(&b"Content-Type"[..], CONTENT_TYPE).expect("static header")
}

fn set_cookie(value: &str) -> Header {
    Header::from_bytes(&b"Set-Cookie"[..], value.as_bytes()).expect("static header")
}
