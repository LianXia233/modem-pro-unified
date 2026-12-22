//! 短信：PDU / 文本两种读法的解析、长短信拼接、按时间排序与存储区用量。
//!
//! 读短信有两条路径：
//!   · 文本模式（`AT+CMGF=1` + `AT+CMGL="ALL"`）：正文由模组给，但**不带 UDH**，
//!     拼接信息要另切一次 PDU 模式（`AT+CMGF=0` + `AT+CMGL=4`）才拿得到；
//!   · PDU 模式：正文/号码/时间/分条全在 PDU 里，由 [`decode_pdu`] 自行解出。
//!
//! 本模块只做纯解析（可单测），收发与缓存见 [`super::modem::Modem`]。
//!
//! 写侧（发 / 删 / 切存储区）也在本文件末尾，口径要点：
//!   · 普通模组走文本模式 `AT+CMGS`：**含非 ASCII 就切 UCS2**（`AT+CSCS="UCS2"` +
//!     `AT+CSMP=17,167,0,8`），地址与正文都按 UCS2 十六进制下发；发完一律切回 IRA，
//!     否则后面读短信时正文会变成一串十六进制（字符集是模组全局状态）；
//!   · FM350 / RW350 走 PDU 模式的标准两段式：`AT+CMGS=<len>` → 等 `>` →
//!     PDU + Ctrl-Z。文本模式在这条 MTK 支线上中文与长短信都不可靠（实测）；
//!   · MT5700 / MT5710 走 PDU 模式的**一次性形态**：`AT+CMGS=<len>` + 字面
//!     `\r`（反斜杠 + r）+ PDU + CR，整条一次写完。该固件不实现 `>` 提示符握手，
//!     真 CR 只会让模组静默；只有本地 `ERROR` / `+CME ERROR` 才退回标准两段式，
//!     `+CMS ERROR` 与超时一律不重试（结果不明，重试会重复投递）；
//!   · 长短信按 UDH 拼接（8 位参考号，GSM7 每段 153 septet / UCS2 每段 67 单元），
//!     不再把每一段当成独立短信发出去；
//!   · 删除：`AT+CMGD=<index>` 单条，`AT+CMGD=1,4` 全部（`4` = 删所有类型）。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::error::{self, msg};

use super::super::at::{error_line, is_ok, Prio};

/// 一条短信。
#[derive(Debug, Clone, Default, Serialize)]
pub struct Sms {
    /// 存储位置（删除该条时用）
    pub index: String,
    pub status: String,
    pub number: String,
    pub timestamp: String,
    pub content: String,
    /// 拼接引用号（同一条长短信的各段相同）
    #[serde(skip_serializing_if = "is_zero")]
    pub part_ref: i32,
    /// 总段数
    #[serde(skip_serializing_if = "is_zero")]
    pub part_total: i32,
    /// 当前段序号（1 起）
    #[serde(skip_serializing_if = "is_zero")]
    pub part_seq: i32,
    /// 各段明细（仅成组的长短信有）
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<SmsPart>,
    /// 方向：空 = 收件（模组存储区），`sent` = 本地发件归档。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub direction: String,
    /// 发件归档记录 id（仅 `direction == "sent"` 时有）。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub archive_id: String,
}

impl Sms {
    /// 是否本地发件归档条目（不在模组存储区里，删除走归档接口）。
    pub fn is_sent(&self) -> bool {
        self.direction == "sent"
    }
}

/// 长短信中的一段。
#[derive(Debug, Clone, Default, Serialize)]
pub struct SmsPart {
    /// 存储位置（删除该段时用）
    pub index: String,
    pub status: String,
    /// 段序号（1 起）
    pub seq: i32,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub timestamp: String,
    pub content: String,
}

/// 短信存储用量（模组会同时上报读/写/接收三个存储区，多数相同）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct SmsStorage {
    pub mem1: String,
    pub mem1_used: i32,
    pub mem1_total: i32,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub mem2: String,
    /// 用量为 0 时字段也不能消失：前端据此算百分比。
    pub mem2_used: i32,
    pub mem2_total: i32,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub mem3: String,
    pub mem3_used: i32,
    pub mem3_total: i32,
    /// 当前存储区（= mem1），前端下拉框靠它选中当前项。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub current: String,
    /// 模组支持的存储区（取自 `AT+CPMS=?`）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub supported: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub raw: String,
}

fn is_zero(v: &i32) -> bool {
    *v == 0
}

/// 一段长短信的拼接信息（来自 UDH 的 IEI=0x00/0x08）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConcatInfo {
    pub reference: i32,
    pub total: i32,
    pub seq: i32,
}

// ====================== SMSC（短信中心号码） ======================

/// 模组上报的短信中心（`AT+CSCA?`）。
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct SmsCenter {
    /// 短信中心号码（保留 `+` 前缀）。
    pub number: String,
    /// TON/NPI 类型字节（常见 129 / 145 / 161；固件没回时为 0）。
    pub smsc_type: i32,
    /// 模组原始应答行（排查用）。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub raw: String,
}

/// 解析 `AT+CSCA?` 的应答行，例如 `+CSCA: "+8613800100500",145`。
///
/// 只认第一条 `+CSCA:`；号码必须通过 [`valid_smsc_number`]，类型缺省为 0。
pub fn parse_csca(resp: &str) -> Option<SmsCenter> {
    let raw = resp
        .lines()
        .map(str::trim)
        .find(|l| l.to_ascii_uppercase().starts_with("+CSCA:"))?
        .to_string();
    let body = raw.split_once(':').map(|(_, b)| b.trim()).unwrap_or("");
    // 号码通常被引号包住（`"+86...",145`）；先按引号整段取出，避免号码内
    // 意外出现逗号时被 split 截断成"看似合法"的前半段。
    let (num, rest) = if let Some(quoted) = body.strip_prefix('"') {
        let end = quoted.find('"')?;
        (
            quoted[..end].trim().to_string(),
            quoted[end + 1..].trim().trim_start_matches(',').trim(),
        )
    } else {
        let (n, r) = body.split_once(',').unwrap_or((body, ""));
        (n.trim().to_string(), r.trim())
    };
    if !valid_smsc_number(&num) {
        return None;
    }
    let smsc_type = rest.parse::<i32>().unwrap_or(0);
    Some(SmsCenter {
        number: num,
        smsc_type,
        raw,
    })
}

/// 校验短信中心号码：可带 `+` 前缀，其余必须是数字，长度 3~20。
///
/// 会拼进 `AT+CSCA="…",<type>`，因此绝不允许引号、逗号、空白或控制字符。
pub fn valid_smsc_number(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t.len() > 21 {
        return false;
    }
    let digits = t.strip_prefix('+').unwrap_or(t);
    if digits.len() < 3 || digits.len() > 20 {
        return false;
    }
    digits.bytes().all(|b| b.is_ascii_digit())
}

/// 校验 `AT+CSCA` 的类型字节（TON/NPI）：只收 128..=255 的常见国际/未知类型。
pub fn valid_smsc_type(t: i32) -> bool {
    (128..=255).contains(&t)
}

/// 把 Unix 秒按给定时区偏移格式化成与模组短信一致的 `YY/MM/DD,HH:MM:SS±ZZ`
/// （ZZ 为 15 分钟单位的时区偏移）。
///
/// 发件归档条目用这个时间戳，才能直接与模组里的收件条目共用 `sort_newest_first`。
pub fn format_archive_timestamp(unix_secs: i64, tz_offset_secs: i64) -> String {
    let local = unix_secs + tz_offset_secs;
    let days = local.div_euclid(86_400);
    let rem = local.rem_euclid(86_400);
    let (y, mo, d) = crate::logging::civil_from_days(days);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    let q = tz_offset_secs / 900;
    format!(
        "{:02}/{:02}/{:02},{:02}:{:02}:{:02}{:+03}",
        y.rem_euclid(100),
        mo,
        d,
        hh,
        mm,
        ss,
        q
    )
}

// ====================== 字节 / 字符集 ======================

/// 短信字符集（由 DCS 判定，TS 23.038 §4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Alphabet {
    Gsm7,
    EightBit,
    Ucs2,
}

/// 从 DCS 判断字符集；压缩位与保留值按 7 位处理。
fn alphabet_of(dcs: u8) -> Alphabet {
    if dcs & 0xC0 == 0x00 || dcs & 0xF0 == 0xF0 {
        match (dcs >> 2) & 0x03 {
            0x01 => return Alphabet::EightBit,
            0x02 => return Alphabet::Ucs2,
            _ => {}
        }
    }
    Alphabet::Gsm7
}

/// 十六进制串 → 字节（长度必须为偶数）。
pub fn hex_to_bytes(s: &str) -> Option<Vec<u8>> {
    if s.is_empty() || s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for i in 0..out.capacity() {
        let v = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
        out.push(v);
    }
    Some(out)
}

/// 字节 → 大写十六进制。
pub fn hex_string(b: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut s = String::with_capacity(b.len() * 2);
    for c in b {
        s.push(DIGITS[(c >> 4) as usize] as char);
        s.push(DIGITS[(c & 0x0F) as usize] as char);
    }
    s
}

/// 是否只有十六进制字符。
fn is_hex_only(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// UTF-16BE 解码（含代理对）；末尾畸形半格丢掉。
pub fn decode_ucs2(b: &[u8]) -> String {
    let b = if b.len() % 2 != 0 {
        &b[..b.len() - 1]
    } else {
        b
    };
    let units: Vec<u16> = b
        .chunks_exact(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

/// GSM 03.38 默认字母表（0x1B 是转义前缀，占位）。
const GSM7_DEFAULT: [char; 128] = [
    '@', '£', '$', '¥', 'è', 'é', 'ù', 'ì', 'ò', 'Ç', '\n', 'Ø', 'ø', '\r', 'Å', 'å', 'Δ', '_',
    'Φ', 'Γ', 'Λ', 'Ω', 'Π', 'Ψ', 'Σ', 'Θ', 'Ξ', '\u{1B}', 'Æ', 'æ', 'ß', 'É', ' ', '!', '"', '#',
    '¤', '%', '&', '\'', '(', ')', '*', '+', ',', '-', '.', '/', '0', '1', '2', '3', '4', '5', '6',
    '7', '8', '9', ':', ';', '<', '=', '>', '?', '¡', 'A', 'B', 'C', 'D', 'E', 'F', 'G', 'H', 'I',
    'J', 'K', 'L', 'M', 'N', 'O', 'P', 'Q', 'R', 'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', 'Ä', 'Ö',
    'Ñ', 'Ü', '§', '¿', 'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o',
    'p', 'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z', 'ä', 'ö', 'ñ', 'ü', 'à',
];

/// GSM 03.38 扩展字母表（0x1B 之后的码位 → 字符）。
///
/// 编解码共用这一份表：两处各写一份必然漂移，而漂移的后果是
/// 「自己能解出来的短信自己发不出去」。
const GSM7_EXT: [(u8, char); 9] = [
    (0x0A, '\u{0C}'),
    (0x14, '^'),
    (0x28, '{'),
    (0x29, '}'),
    (0x2F, '\\'),
    (0x3C, '['),
    (0x3E, ']'),
    (0x40, '|'),
    (0x65, '€'),
];

/// 转义（0x1B）之后的扩展字符。
fn gsm7_ext(c: u8) -> Option<char> {
    GSM7_EXT
        .iter()
        .find(|(code, _)| *code == c)
        .map(|(_, ch)| *ch)
}

/// 文本 → septet 序列（0x1B 转义字符展开成两个 septet）。
///
/// 有一个字符不在默认字母表 / 扩展表里就返回 `None`，调用方据此改走 UCS2。
/// **扩展表必须先查**：默认表第 27 位的占位符正是 `0x1B` 本身，
/// 顺序反了会把 `€` 编码成裸转义符。
pub fn string_to_gsm7(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for c in text.chars() {
        if let Some((code, _)) = GSM7_EXT.iter().find(|(_, ch)| *ch == c) {
            out.push(0x1B);
            out.push(*code);
            continue;
        }
        out.push(GSM7_DEFAULT.iter().position(|x| *x == c)? as u8);
    }
    Some(out)
}

/// septet 序列 → LSB 在前的 7 位压缩字节（`unpack7bit` 的逆运算）。
///
/// 末字节不足 7 位的地方补 0，与模组行为一致。
pub fn pack7(seps: &[u8]) -> Vec<u8> {
    let n = seps.len();
    let mut out = vec![0u8; (n * 7).div_ceil(8)];
    for (i, &s) in seps.iter().enumerate() {
        let v = (s & 0x7F) as u16;
        let bit = i * 7;
        let (idx, off) = (bit / 8, bit % 8);
        out[idx] |= (v << off) as u8;
        // off >= 2 时高位会溢出当前字节，需要落到下一字节；
        // off 为 0 / 1 时 7 位数据刚好还在本字节内。
        if off > 1 && idx + 1 < out.len() {
            out[idx + 1] |= (v >> (8 - off)) as u8;
        }
    }
    out
}

/// LSB 在前的 7 位压缩数据 → n 个 septet。
fn unpack7bit(b: &[u8], n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| {
            let bit = i * 7;
            let (idx, off) = (bit / 8, (bit % 8) as u32);
            let mut v = 0u16;
            if idx < b.len() {
                v = (b[idx] as u16) >> off;
            }
            if idx + 1 < b.len() {
                v |= (b[idx + 1] as u16) << (8 - off);
            }
            (v & 0x7F) as u8
        })
        .collect()
}

/// UDH 占用 n 字节时，7 位流里被顶掉的 septet 数（向上取整）。
fn septet_pad(n_bytes: usize) -> usize {
    let bits = n_bytes * 8;
    if bits % 7 == 0 {
        bits / 7
    } else {
        bits / 7 + 1
    }
}

/// septet 序列 → 文本（0x1B 走扩展表）。
fn decode_gsm7(seps: &[u8]) -> String {
    let mut s = String::new();
    let mut i = 0;
    while i < seps.len() {
        let c = seps[i];
        if c == 0x1B {
            if let Some(&next) = seps.get(i + 1) {
                if let Some(r) = gsm7_ext(next) {
                    s.push(r);
                }
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        s.push(GSM7_DEFAULT[(c & 0x7F) as usize]);
        i += 1;
    }
    // 7 位数据末尾常见补位 CR，不是正文
    s.trim_end_matches('\r').to_string()
}

// ====================== PDU ======================

/// 半字节 → 号码字符；0x0F（补位）与越界值不产出。
fn bcd_digit(v: u8) -> Option<char> {
    match v {
        0..=9 => Some((b'0' + v) as char),
        0x0A => Some('*'),
        0x0B => Some('#'),
        _ => None,
    }
}

/// 一个字节 → 两位数字符串（低半字节在前）；含非法半字节返回 None。
fn bcd_pair(x: u8) -> Option<String> {
    let (lo, hi) = (x & 0x0F, x >> 4);
    if lo > 9 || hi > 9 {
        return None;
    }
    Some(format!("{}{}", (b'0' + lo) as char, (b'0' + hi) as char))
}

/// 解码 PDU 里的地址字段：1 字节"数字个数" + 1 字节类型 + BCD 半字节。
///
/// 号码前**不**无脑补 `+`：只有 TON = 001 才算国际号。
fn decode_pdu_address(b: &[u8], p: usize) -> Result<(String, usize), String> {
    if p + 1 >= b.len() {
        return Err("pdu 在地址字段处被截断".into());
    }
    let digits = b[p] as usize;
    let toa = b[p + 1];
    let p = p + 2;
    if digits == 0 {
        return Ok((String::new(), p)); // 状态报告没有号码
    }
    if digits > 20 {
        return Err(format!("pdu 地址长度异常: {digits}"));
    }
    let n_bytes = digits.div_ceil(2);
    if p + n_bytes > b.len() {
        return Err("pdu 在地址数字处被截断".into());
    }
    let mut num = String::new();
    for i in 0..n_bytes {
        let x = b[p + i];
        if let Some(c) = bcd_digit(x & 0x0F) {
            num.push(c);
        }
        if let Some(c) = bcd_digit((x >> 4) & 0x0F) {
            num.push(c);
        }
    }
    if (toa >> 4) & 0x07 == 0x01 {
        num.insert(0, '+');
    }
    Ok((num, p + n_bytes))
}

/// 7 字节 BCD 的 TP-SCTS → 与文本模式一致的 `YY/MM/DD,HH:MM:SS±ZZ`。
///
/// 时区单位是 15 分钟，bit3 是符号位；BCD 值异常时返回空串（上层按"时间未知"排在最后）。
pub fn pdu_time(b: &[u8]) -> String {
    if b.len() < 7 {
        return String::new();
    }
    let mut parts = Vec::with_capacity(6);
    for x in &b[..6] {
        match bcd_pair(*x) {
            Some(s) => parts.push(s),
            None => return String::new(),
        }
    }
    let mag = (b[6] & 0x07) as i32 * 10 + (b[6] >> 4) as i32;
    let tz = if mag <= 56 {
        let sign = if b[6] & 0x08 != 0 { '-' } else { '+' };
        format!("{sign}{mag:02}")
    } else {
        String::new()
    };
    format!(
        "{}/{}/{},{}:{}:{}{}",
        parts[0], parts[1], parts[2], parts[3], parts[4], parts[5], tz
    )
}

/// 从一条 `SMS-DELIVER` 的 PDU 里提取拼接 IE（只解到 UDH）。
pub fn parse_concat_udh(b: &[u8]) -> Option<ConcatInfo> {
    let p = 1 + *b.first()? as usize;
    let fo = *b.get(p)?;
    let p = p + 1;
    if fo & 0x03 != 0 || fo & 0x40 == 0 {
        return None;
    }
    // 发件人地址
    let len = *b.get(p)? as usize;
    let mut p = p + 2 + len.div_ceil(2);
    // PID + DCS + SCTS(7) + UDL
    p += 10;
    let udhl = *b.get(p)? as usize;
    let p = p + 1;
    let end = p + udhl;
    if udhl == 0 || end > b.len() {
        return None;
    }
    let mut i = p;
    while i + 1 < end {
        let (iei, iel) = (b[i], b[i + 1] as usize);
        let body = i + 2;
        if body + iel > end {
            break; // 残缺 IE，放弃
        }
        match iei {
            0x00 if iel >= 3 => {
                return Some(ConcatInfo {
                    reference: b[body] as i32,
                    total: b[body + 1] as i32,
                    seq: b[body + 2] as i32,
                })
            }
            0x08 if iel >= 4 => {
                return Some(ConcatInfo {
                    reference: ((b[body] as i32) << 8) | b[body + 1] as i32,
                    total: b[body + 2] as i32,
                    seq: b[body + 3] as i32,
                })
            }
            _ => {}
        }
        i = body + iel;
    }
    None
}

/// 解码一条 PDU（SMS-DELIVER / SMS-SUBMIT）。
///
/// 只填号码/时间/正文与拼接信息；存储位置与状态由调用方从 `+CMGL:` 头里取。
pub fn decode_pdu(pdu: &str) -> Result<(Sms, ConcatInfo), String> {
    let up = pdu.trim().to_uppercase();
    let b = hex_to_bytes(&up).ok_or("pdu 不是合法的十六进制串")?;
    if b.len() < 2 {
        return Err("pdu 不是合法的十六进制串".into());
    }
    let p = 1 + b[0] as usize;
    let fo = *b.get(p).ok_or("pdu 在短信中心地址处被截断")?;
    let mut p = p + 1;
    let (mti, udhi) = (fo & 0x03, fo & 0x40 != 0);
    // SMS-SUBMIT 比 DELIVER 多一个 TP-MR（在地址**之前**），有效期长度也由 FO 决定
    let mut vp_len = 0usize;
    match mti {
        0x00 => {}
        0x01 => {
            if p >= b.len() {
                return Err("pdu 在 TP-MR 处被截断".into());
            }
            p += 1;
            match (fo >> 3) & 0x03 {
                0x01 | 0x03 => vp_len = 7,
                0x02 => vp_len = 1,
                _ => {}
            }
        }
        _ => return Err("unsupported PDU type".into()),
    }
    let (num, np) = decode_pdu_address(&b, p)?;
    p = np;
    let mut out = Sms {
        number: num,
        ..Default::default()
    };
    if p + 1 >= b.len() {
        return Err("pdu 在 PID/DCS 处被截断".into());
    }
    p += 1; // TP-PID 用不上
    let dcs = b[p];
    p += 1;
    if mti == 0x00 {
        if p + 7 > b.len() {
            return Err("pdu 在 TP-SCTS 处被截断".into());
        }
        out.timestamp = pdu_time(&b[p..p + 7]);
        p += 7;
    }
    p += vp_len;
    let udl = *b.get(p).ok_or("pdu 在 UDL 处被截断")? as usize;
    let p = p + 1;
    let ud = &b[p..];

    let mut ci = ConcatInfo {
        reference: 0,
        total: 0,
        seq: 0,
    };
    let mut has_ci = false;
    if mti == 0x00 {
        if let Some(c) = parse_concat_udh(&b) {
            ci = c;
            has_ci = true;
        }
    }

    let mut data = ud;
    let mut udh_bytes = 0usize;
    if udhi && !ud.is_empty() {
        udh_bytes = 1 + ud[0] as usize;
        if udh_bytes > ud.len() {
            return Err("pdu 的 UDH 长度越界".into());
        }
        data = &ud[udh_bytes..];
    }
    out.content = match alphabet_of(dcs) {
        Alphabet::Ucs2 => decode_ucs2(data),
        Alphabet::EightBit => hex_string(data),
        Alphabet::Gsm7 => {
            let mut seps = unpack7bit(ud, udl);
            let skip = septet_pad(udh_bytes);
            if skip > 0 {
                seps = if skip < seps.len() {
                    seps[skip..].to_vec()
                } else {
                    Vec::new()
                };
            }
            decode_gsm7(&seps)
        }
    };
    if !has_ci {
        ci = ConcatInfo {
            reference: 0,
            total: 0,
            seq: 0,
        };
    }
    Ok((out, ci))
}

// ====================== +CMGL 应答解析 ======================

/// 按逗号切分 `+CMGL` 行字段：引号内的逗号不分割，空字段保留。
pub fn split_cmgl_fields(s: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    for r in s.chars() {
        match r {
            '"' => in_quote = !in_quote,
            ',' if !in_quote => {
                fields.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(r),
        }
    }
    fields.push(cur.trim().to_string());
    fields
}

/// 解析一条 `+CMGL` 头：`<index>,<stat>,<oa/da>,[<alpha>],[<scts>]`。
fn parse_cmgl_header(line: &str) -> Option<Sms> {
    let up = line.to_uppercase();
    let idx = up.find("+CMGL:")?;
    let f = split_cmgl_fields(&line[idx + "+CMGL:".len()..]);
    if f.len() < 2 || f[0].is_empty() {
        return None;
    }
    Some(Sms {
        index: f[0].clone(),
        status: f[1].clone(),
        number: f.get(2).cloned().unwrap_or_default(),
        timestamp: f.get(4).cloned().unwrap_or_default(),
        ..Default::default()
    })
}

/// 解析文本模式（`AT+CMGL="ALL"`）的完整应答。
///
/// 正文可能跨多行，一直累加到下一条 `+CMGL` 或应答结束。
pub fn parse_sms_list(resp: &str) -> Vec<Sms> {
    let mut list = Vec::new();
    let mut cur: Option<Sms> = None;
    for line in resp.lines() {
        if let Some(mut s) = parse_cmgl_header(line) {
            if let Some(prev) = cur.take() {
                list.push(finish_sms(prev));
            }
            s.content = String::new();
            cur = Some(s);
            continue;
        }
        let t = line.trim();
        if t.is_empty()
            || t == "OK"
            || t == "ERROR"
            || t.starts_with("AT+")
            || t.starts_with("+CME")
            || t.starts_with("+CMS")
        {
            continue;
        }
        if let Some(s) = cur.as_mut() {
            if s.content.is_empty() {
                s.content = t.to_string();
            } else {
                s.content.push('\n');
                s.content.push_str(t);
            }
        }
    }
    if let Some(prev) = cur.take() {
        list.push(finish_sms(prev));
    }
    list
}

/// 收尾：文本模式下的正文可能是 UTF-16BE 十六进制，尝试还原。
fn finish_sms(mut s: Sms) -> Sms {
    s.content = decode_sms_text(&s.content);
    s
}

/// 解析 PDU 模式（`AT+CMGF=0` + `AT+CMGL=4`）的应答。
///
/// 返回短信列表与「存储位置 → 拼接信息」。夹杂在应答里的 URC 行不是十六进制，
/// 会被跳过；只有消费掉一条 PDU 之后才认下一段，因此不会错配。
///
/// **解不出来的条目直接丢弃**，不再留一条空的 `Sms`：
/// 已发送区里常见 SMS-STATUS-REPORT（MTI=2，本解码器不认），留着空条目会在
/// 页面上显示成一条「没有号码、没有正文」的鬼短信，还会把下面的长短信分组带偏。
/// 头部行先缓存，正文解成功才落地。
pub fn parse_pdu_list(resp: &str) -> (Vec<Sms>, HashMap<String, ConcatInfo>) {
    let mut list: Vec<Sms> = Vec::new();
    let mut concat = HashMap::new();
    let mut head: Option<Sms> = None;
    for line in resp.lines() {
        let up = line.to_uppercase();
        if let Some(idx) = up.find("+CMGL:") {
            let f = split_cmgl_fields(&line[idx + "+CMGL:".len()..]);
            head = None;
            if f.is_empty() || f[0].is_empty() {
                continue;
            }
            let mut s = Sms {
                index: f[0].clone(),
                ..Default::default()
            };
            if let Some(st) = f.get(1) {
                s.status = st.clone();
            }
            head = Some(s);
            continue;
        }
        let Some(h) = head.as_ref() else { continue };
        let t = line.trim();
        if t.is_empty() || !is_hex_only(t) || t.len() % 2 != 0 {
            // URC / 空行：不打断「头 + 正文」的配对，等下一条真正的 PDU
            continue;
        }
        let (idx, status) = (h.index.clone(), h.status.clone());
        head = None;
        if let Ok((mut s, ci)) = decode_pdu(t) {
            s.index = idx.clone();
            s.status = status;
            if ci.total >= 2 && ci.seq >= 1 && ci.seq <= ci.total {
                concat.insert(idx, ci);
            }
            list.push(s);
        }
    }
    (list, concat)
}

/// 一条 PDU 是不是 SMS-DELIVER / SMS-SUBMIT（MTI 0/1）。
///
/// 用于把 SMS-STATUS-REPORT（MTI=2）与 SMS-PP 数据（MTI=3）挡在拼接解析之外：
/// 它们的字段布局不同（状态报告没有 SCTS 之后那套 UDH 偏移），
/// 硬按 DELIVER 去读 UDH 会凑出一个假的「第 1/2 段」。
fn is_deliver_or_submit(pdu: &str) -> bool {
    let Some(b) = hex_to_bytes(pdu.trim()) else {
        return false;
    };
    // [SMSC 长度][FO]：至少两个字节才谈得上 FO
    let sc_len = match b.first() {
        Some(v) => 1 + *v as usize,
        None => return false,
    };
    match b.get(sc_len) {
        Some(fo) => fo & 0x03 <= 1,
        None => false,
    }
}

/// 解析 PDU 模式读全部短信的应答，只返回「存储位置 → 拼接信息」。
pub fn parse_pdu_concat_list(resp: &str) -> HashMap<String, ConcatInfo> {
    let mut out = HashMap::new();
    let mut index = String::new();
    for line in resp.lines() {
        let up = line.to_uppercase();
        if let Some(i) = up.find("+CMGL:") {
            let f = split_cmgl_fields(&line[i + "+CMGL:".len()..]);
            if let Some(first) = f.first() {
                if !first.is_empty() {
                    index = first.clone();
                }
            }
            continue;
        }
        let t = line.trim();
        if index.is_empty()
            || t.is_empty()
            || t == "OK"
            || t == "ERROR"
            || t.starts_with("AT+")
            || t.starts_with("+CME")
            || t.starts_with("+CMS")
        {
            continue;
        }
        // 状态报告不是 DELIVER：布局不同，按 DELIVER 读 UDH 会读出假的分段信息
        if is_deliver_or_submit(t) {
            if let Some(b) = hex_to_bytes(t) {
                if let Some(ci) = parse_concat_udh(&b) {
                    out.insert(index.clone(), ci);
                }
            }
        }
        index.clear(); // 一行 PDU 对应一条记录
    }
    out
}

// ====================== 长短信拼接 ======================

/// 把同一条长短信的各段合并为「父条目 + parts 子表」。
///
/// `concat` 为空时原样返回（退化为平铺列表）。
#[allow(dead_code)]
pub fn group_sms_concat(list: Vec<Sms>, concat: &HashMap<String, ConcatInfo>) -> Vec<Sms> {
    if concat.is_empty() {
        return list;
    }
    struct Group {
        out_idx: usize,
        seqs: HashSet<i32>,
    }
    let mut pending: HashMap<String, Vec<Group>> = HashMap::new();
    let mut out: Vec<Sms> = Vec::with_capacity(list.len());

    for mut s in list {
        let Some(ci) = concat.get(&s.index).copied() else {
            out.push(s);
            continue;
        };
        if ci.total < 2 || ci.seq < 1 || ci.seq > ci.total {
            out.push(s);
            continue;
        }
        s.part_ref = ci.reference;
        s.part_total = ci.total;
        s.part_seq = ci.seq;

        // 同一 key 下可能有多组（引用号是 8 位，会撞号），段号重复时另起一组
        let key = format!("{}|{}|{}", s.number, ci.reference, ci.total);
        let groups = pending.entry(key).or_default();
        let target = groups
            .iter_mut()
            .find(|g| !g.seqs.contains(&ci.seq))
            .map(|g| g.out_idx);
        let out_idx = match target {
            Some(idx) => idx,
            None => {
                out.push(s.clone()); // 先以本段作为父条目占位
                let idx = out.len() - 1;
                groups.push(Group {
                    out_idx: idx,
                    seqs: HashSet::new(),
                });
                idx
            }
        };
        if let Some(g) = groups.iter_mut().find(|g| g.out_idx == out_idx) {
            g.seqs.insert(ci.seq);
        }
        out[out_idx].parts.push(SmsPart {
            index: s.index.clone(),
            status: s.status.clone(),
            seq: ci.seq,
            timestamp: s.timestamp.clone(),
            content: s.content.clone(),
        });
    }

    for item in out.iter_mut() {
        if item.parts.len() < 2 {
            // 只有 1 段（其余段缺失/已删）不算分条：清掉子表，保留 part_total/part_seq
            item.parts.clear();
            continue;
        }
        item.parts.sort_by_key(|p| p.seq);
        item.content = item.parts.iter().map(|p| p.content.as_str()).collect();
        let first = item.parts[0].clone();
        item.index = first.index;
        item.status = first.status;
        item.timestamp = first.timestamp;
        item.part_seq = first.seq;
    }
    out
}

/// 跨读取的长短信暂存器（最多保留 [`PartialStore::CAP`] 条未完成的长短信）。
///
/// ## 为什么需要它
///
/// `group_sms_concat` 只在**同一次 `AT+CMGL` 结果**里重组。网络侧分批投递、
/// 或用户在两条之间点了刷新时，每一片都会被当成独立短信显示出来 ——
/// 接收侧没有「上一次读到哪」的概念。
///
/// 这里按 `(号码, 引用号, 总段数)` 暂存已见分片：
/// - 集齐 `1..=total` 才输出一条完整长短信（带 `parts`）；
/// - 未集齐的**不输出**（半截正文比不显示更糟）；
/// - 上限 16 条，超出淘汰最早的一条（防止恶意/异常引用号把内存撑大）。
#[derive(Default)]
pub struct PartialStore {
    sets: Vec<(String, Sms)>,
}

impl PartialStore {
    /// 同时暂存的长短信上限。
    pub const CAP: usize = 16;

    pub fn clear(&mut self) {
        self.sets.clear();
    }

    /// 合并一批读到的短信；`concat` 来自 `read_concat_info` / PDU 解析。
    pub fn merge(&mut self, list: Vec<Sms>, concat: &HashMap<String, ConcatInfo>) -> Vec<Sms> {
        if concat.is_empty() {
            return list;
        }
        let mut out: Vec<Sms> = Vec::with_capacity(list.len());
        for s in list {
            let Some(ci) = concat.get(&s.index).copied() else {
                out.push(s);
                continue;
            };
            if ci.total < 2 || ci.seq < 1 || ci.seq > ci.total {
                out.push(s);
                continue;
            }
            let base = format!("{}|{}|{}", s.number, ci.reference, ci.total);
            // 同引用号可能撞号：段号已存在的组不能再塞
            let mut idx = self
                .sets
                .iter()
                .position(|(k, p)| k.starts_with(&base) && !p.parts.iter().any(|x| x.seq == ci.seq));
            if idx.is_none() {
                if self.sets.len() >= Self::CAP {
                    self.sets.remove(0);
                }
                let mut parent = s.clone();
                parent.part_ref = ci.reference;
                parent.part_total = ci.total;
                parent.part_seq = ci.seq;
                parent.parts.clear();
                let key = format!("{base}#{}", self.sets.len() + 1);
                self.sets.push((key, parent));
                idx = Some(self.sets.len() - 1);
            }
            let i = idx.expect("刚插入过");
            {
                let parent = &mut self.sets[i].1;
                if !parent.parts.iter().any(|x| x.seq == ci.seq) {
                    parent.parts.push(SmsPart {
                        index: s.index.clone(),
                        status: s.status.clone(),
                        seq: ci.seq,
                        timestamp: s.timestamp.clone(),
                        content: s.content.clone(),
                    });
                }
            }
            let total = self.sets[i].1.part_total;
            let complete = {
                let seqs: HashSet<i32> = self.sets[i].1.parts.iter().map(|p| p.seq).collect();
                (1..=total).all(|n| seqs.contains(&n))
            };
            if complete {
                let (_, mut parent) = self.sets.remove(i);
                finalize_group(&mut parent);
                out.push(parent);
            }
        }
        out
    }
}

/// 把已集齐的分片收成一条父条目。
fn finalize_group(item: &mut Sms) {
    item.parts.sort_by_key(|p| p.seq);
    item.content = item.parts.iter().map(|p| p.content.as_str()).collect();
    if let Some(first) = item.parts.first().cloned() {
        item.index = first.index;
        item.status = first.status;
        item.timestamp = first.timestamp;
        item.part_seq = first.seq;
    }
}

// ====================== 排序 / 未读统计 ======================

/// 3GPP 时间戳 → 可比较整数（只取日期与时间，时区不参与比较）。
pub fn time_key(ts: &str) -> Option<i64> {
    let ts = ts.trim();
    let bytes = ts.as_bytes();
    let num = |i: usize| -> Option<i64> {
        let s = ts.get(i..i + 2)?;
        if s.bytes().all(|b| b.is_ascii_digit()) {
            s.parse().ok()
        } else {
            None
        }
    };
    if bytes.len() < 17
        || bytes.get(2) != Some(&b'/')
        || bytes.get(5) != Some(&b'/')
        || bytes.get(8) != Some(&b',')
        || bytes.get(11) != Some(&b':')
        || bytes.get(14) != Some(&b':')
    {
        return None;
    }
    let (y, mo, d) = (num(0)?, num(3)?, num(6)?);
    let (h, mi, s) = (num(9)?, num(12)?, num(15)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 59 {
        return None; // 模组偶尔会吐全 0 或越界的时间
    }
    Some((2000 + y) * 10_000_000_000 + mo * 100_000_000 + d * 1_000_000 + h * 10_000 + mi * 100 + s)
}

/// 按时间倒序排列（最新的在最前）；时间无效的条目排在最后并保持原相对顺序。
pub fn sort_newest_first(list: Vec<Sms>) -> Vec<Sms> {
    let mut indexed: Vec<(usize, Sms)> = list.into_iter().enumerate().collect();
    let keys: Vec<Option<i64>> = indexed
        .iter()
        .map(|(_, s)| time_key(&s.timestamp))
        .collect();
    indexed.sort_by(|(ia, _), (ib, _)| match (keys[*ia], keys[*ib]) {
        (Some(a), Some(b)) => b.cmp(&a),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    indexed.into_iter().map(|(_, s)| s).collect()
}

/// 单条短信的状态是否为「未读」。
///
/// 文本模式是 `REC UNREAD` 字样；PDU 模式的 `<stat>` 是数字，0 = 未读。
/// 空状态判未读 = false：拿不到状态时宁可少算。
pub fn sms_status_unread(status: &str) -> bool {
    let st = status.trim().trim_matches('"').trim();
    if st.is_empty() {
        return false;
    }
    if st.to_uppercase().contains("UNREAD") {
        return true;
    }
    st.parse::<i64>().map(|n| n == 0).unwrap_or(false)
}

/// 统计未读条数。
pub fn count_unread(list: &[Sms]) -> usize {
    list.iter().filter(|s| sms_status_unread(&s.status)).count()
}

// ====================== 存储用量 ======================

/// 存储区名称校验（会拼进 `AT+CPMS="…","…","…"`，必须卡死）。
pub fn valid_mem(mem: &str) -> bool {
    matches!(mem.trim().to_uppercase().as_str(), "SM" | "ME" | "MT")
}

// ====================== 写操作：发送 / 删除 / 切存储区 ======================

/// 单条短信的容量（UCS2 70 个字符、7bit 160 个），超了要分段。
const UCS2_LIMIT: usize = 70;
const ASCII_LIMIT: usize = 160;
/// 发一条要比普通命令耐心：模组要等到网络回执才吐 OK。
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// `AT+CMGS=<len>` 之后等 `>` 提示符的预算（标准两段式）。
const SMS_PROMPT_TIMEOUT: Duration = Duration::from_secs(10);

/// `AT+CNMI` 没设成时的重试间隔。
///
/// URC 循环 1 秒一拍地调 [`Modem::ensure_sms_urc`]：模组刚开机 / SIM 还没就绪时
/// `AT+CNMI` 就是会失败，不限速等于每秒一次串口往返，把正常查询全堵住。
const SMS_URC_RETRY_GAP: Duration = Duration::from_secs(30);

static SMS_URC_LAST_TRY: OnceLock<Mutex<HashMap<u32, Instant>>> = OnceLock::new();

/// 这台模组现在该不该再试一次 `AT+CNMI`（顺手记下本次尝试时刻）。
fn sms_urc_try_due(modem_id: u32) -> bool {
    let m = SMS_URC_LAST_TRY.get_or_init(Default::default);
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if let Some(t) = g.get(&modem_id) {
        if now.saturating_duration_since(*t) < SMS_URC_RETRY_GAP {
            return false;
        }
    }
    g.insert(modem_id, now);
    true
}

/// 撤回限速记录：会话已经确定要重来（换命令口 / `AT+CFUN=1,1` 复位），
/// 下一拍就该立刻再试一次，而不是等满 30 秒。
pub(crate) fn sms_urc_forget(modem_id: u32) {
    if let Some(m) = SMS_URC_LAST_TRY.get() {
        m.lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&modem_id);
    }
}

/// PDU 提交的两种形态（见模块头）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PduSubmitForm {
    /// MT5700 / MT5710：`AT+CMGS=<len>` + 字面 `\r` + PDU + CR，整条一次写完。
    OneShot,
    /// FM350 / RW350 及其它标准 3GPP 模组：`AT+CMGS=<len>` → `>` → PDU + Ctrl-Z。
    TwoStep,
}

/// 一次发送的结果。
#[derive(Debug, Clone, Serialize)]
pub struct SmsSendResult {
    pub modem_id: u32,
    pub phone: String,
    /// 实际分了几条发出去（超长自动分段）
    pub parts: usize,
    /// 是否走了 UCS2（中文 / emoji 会走）
    pub ucs2: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl super::Modem {
    /// 发一条短信（超长自动分段）。
    pub fn send_sms(&self, phone: &str, content: &str) -> error::Result<SmsSendResult> {
        // 号码先剥掉分隔符：`+86 138-0013-8000` 这种抄写在文本模式里会被当成
        // 地址字符直接发出去（引号里的空格模组不答应），PDU 模式也一样要纯数字。
        let phone = strip_phone_separators(phone.trim());
        let content = content.trim();
        if phone.is_empty() {
            return Err(msg("收件号码不能为空"));
        }
        if content.is_empty() {
            return Err(msg("短信内容不能为空"));
        }
        // `+CMTI` 掉电不保存（MT5700 手册 8.3.4）：每次会话第一次碰短信时补一次。
        self.ensure_sms_urc();
        // MT5700 / MT5710：只认「长度 + 字面 \r + PDU」的一次性形态，
        // 标准两段式在它上面会静默（见模块头）。
        if self.is_mt5700() {
            return self.send_sms_pdu(&phone, content, PduSubmitForm::OneShot);
        }
        // 广和通 MTK 平台（FM350 / RW350）走标准两段式 PDU：文本模式在它上面
        // 中文与长短信都不可靠（实测）。
        if self.is_fibocom_mtk() {
            return self.send_sms_pdu(&phone, content, PduSubmitForm::TwoStep);
        }
        // 号码里的 + 在 UCS2 下也要一起编码，所以只看有没有非 ASCII 字符
        let ucs2 = !content.is_ascii() || !phone.is_ascii();
        let parts = split_content(content, ucs2);
        // 文本模式（`AT+CMGS="号码"` + 正文）**无法携带 UDH**：多条发出去就是
        // 几条彼此独立的短信，接收端不会拼成一条。超长直接改走 PDU ——
        // `build_submit_parts` 会按 8 位参考号生成带 UDH 的级联分片。
        if parts.len() > 1 {
            return self.send_sms_pdu(&phone, content, PduSubmitForm::TwoStep);
        }
        // 走到这里一定只有一段（多段已在上面转 PDU），没有「已分 N 条」的提示。
        let note: Option<String> = None;

        self.with_at_prio(Prio::Bulk, |p| {
            let t = self.cmd_timeout;
            p.command("AT+CMGF=1", t)?;
            if ucs2 {
                p.command("AT+CSCS=\"UCS2\"", t)?;
                p.command("AT+CSMP=17,167,0,8", t)?;
            } else {
                p.command("AT+CSCS=\"IRA\"", t)?;
                // TP-DCS 也是全局状态：上一次中文发送把它设成了 8（UCS2），
                // 不复位的话这条英文短信会按 UCS2 发出去，对方收到的是乱码。
                p.command("AT+CSMP=17,167,0,0", t)?;
            }
            for part in &parts {
                let addr = if ucs2 {
                    utf16_hex(&phone)
                } else {
                    phone.to_string()
                };
                let body = if ucs2 { utf16_hex(part) } else { part.clone() };
                p.write_raw(&format!("AT+CMGS=\"{addr}\"\r"))?;
                // 失败路径必须发 "\u{1b}" 复位：模组会停在「等短信正文」的半开状态，
                // 下一条 AT 命令会被当成正文吞掉（PDU 路径已有同样处理）。
                let prompt = match p.read_until_marker(">", t) {
                    Ok(x) => x,
                    Err(e) => {
                        let _ = p.write_raw("\u{1b}");
                        return Err(e);
                    }
                };
                if !prompt.contains('>') {
                    let _ = p.write_raw("\u{1b}");
                    return Err(msg("模组没给出发送提示符（>），短信未发出"));
                }
                p.write_raw(&format!("{body}\u{1a}"))?;
                let resp = p.read_response(SEND_TIMEOUT)?;
                if !is_ok(&resp) {
                    let _ = p.write_raw("\u{1b}");
                    return Err(msg(format!("模组拒绝发送：{}", resp.trim())));
                }
            }
            Ok(())
        })?;
        // 字符集是全局状态：不切回来的话，之后读到的正文会是一串十六进制
        let _ = self.at_cmd_prio(Prio::Bulk, "AT+CSCS=\"IRA\"");

        Ok(SmsSendResult {
            modem_id: self.id,
            phone: phone.to_string(),
            parts: parts.len(),
            ucs2,
            note,
        })
    }

    /// PDU 模式发短信（MT5700 / FM350 系列专用路径）。
    ///
    /// 分片由 [`build_submit_parts`] 完成：单条能装下就不带 UDH；超长则按 8 位
    /// 参考号加连接头（GSM7 每段 153 septet / UCS2 每段 67 个 UTF-16 单元），
    /// 让接收端能把它们重新拼成一条。
    ///
    /// 提交形态按 `form` 分流：MT5700 一次性、FM350 标准两段式。
    fn send_sms_pdu(
        &self,
        phone: &str,
        content: &str,
        form: PduSubmitForm,
    ) -> error::Result<SmsSendResult> {
        let parts = build_submit_parts(phone, content).map_err(msg)?;
        if parts.is_empty() {
            return Err(msg("短信内容不能为空"));
        }
        let total = parts.len();
        let ucs2 = string_to_gsm7(content).is_none();
        let note = if total > 1 {
            Some(format!("内容超长，已分成 {total} 段长短信发送"))
        } else {
            None
        };

        self.with_at_prio(Prio::Bulk, |p| {
            let t = self.cmd_timeout;
            p.command("AT+CMGF=0", t)?;
            // 分段发送中途失败时，要说清「已经成功几段、一共几段」——
            // 只报一句「发送失败」的话，用户不知道该不该重发整条
            for part in &parts {
                let resp = match submit_pdu_part(p, part, form) {
                    Ok(r) => r,
                    Err(e) => {
                        // 模组可能正卡在「等 PDU」的半开输入态：不 ESC 的话，
                        // 紧跟着的 AT+CPMS? 会被当成 PDU 吞掉。
                        let _ = p.write_raw("\u{1b}");
                        return Err(msg(format!(
                            "第 {}/{} 段发送失败（已成功 {}/{} 段）：{e}；\
                             结果不明时请勿重复发送",
                            part.part_number,
                            part.parts_count,
                            part.part_number - 1,
                            part.parts_count
                        )));
                    }
                };
                if !is_ok(&resp) {
                    let _ = p.write_raw("\u{1b}");
                    return Err(msg(pdu_send_failure(
                        (part.part_number - 1) as usize,
                        part.parts_count as usize,
                        &resp,
                    )));
                }
            }
            Ok(())
        })?;
        // 短信模式是全局状态：FM350 后续要按文本模式读，切回 1；
        // MT5700 本来就走 PDU，留在 0（它的文本模式不可靠）。
        let restore = match form {
            PduSubmitForm::OneShot => "AT+CMGF=0",
            PduSubmitForm::TwoStep => "AT+CMGF=1",
        };
        let _ = self.at_cmd_prio(Prio::Bulk, restore);

        Ok(SmsSendResult {
            modem_id: self.id,
            phone: phone.to_string(),
            parts: total,
            ucs2,
            note,
        })
    }

    /// 保证 `+CMTI` 上报开着（**所有厂商**；MT5700/FM350 只是掉电不保存的典型）。
    ///
    /// 只看「当前是否已按 `2,1,…` 上报」：已经是目标状态就立即标记完成，不重复写。
    /// 旧实现只对 MT5700/FM350 arm —— 别的固件若默认 `0,0,0,0,0`（换固件/换卡常见），
    /// 永远不会有 `+CMTI`，而读短信只由 `+CMTI`/页面/WS 触发，于是新短信既不进页面
    /// 也不推微信，界面还没有任何异常提示。
    ///
    /// 确认成功就永久不再发（`sms_urc_ready`）；没确认成也按
    /// [`SMS_URC_RETRY_GAP`] 限速，不会每拍都占串口。
    ///
    /// `pub(crate)`：URC 循环（`http::loops`）每轮也调它 —— 不主动 arm 的话，
    /// 「没人开页面就没有 +CMTI，没有 +CMTI 就没人调 read_sms」是个死循环，
    /// MT5700 重启后 CNMI 回到默认值，新短信就再也推不动页面/微信。
    pub(crate) fn ensure_sms_urc(&self) {
        if self.sms_urc_ready.load(Ordering::Relaxed) {
            return;
        }
        // 限速闸：URC 循环 1 秒一拍，模组没就绪（刚开机 / SIM 未就绪）时
        // AT+CNMI 会一直失败 —— 不设闸就是每秒一次串口往返，把查询都堵住。
        if !sms_urc_try_due(self.id) {
            return;
        }
        let armed = self
            .with_at_prio(Prio::Bulk, |p| -> error::Result<bool> {
                let t = self.cmd_timeout;
                // 详细错误码（`+CME ERROR: memory busy` 而不是光 `ERROR`）：
                // 发送/删除失败时页面能直接看懂，不用去查 CME 表。失败无所谓，
                // 有些固件不支持 2，此时仍是简短错误码，功能不受影响。
                let _ = p.command("AT+CMEE=2", t);
                let cur = p.command("AT+CNMI?", t).unwrap_or_default();
                // 只要求「新短信 → +CMTI」这一项（第 1、2 个参数 = 2,1）；
                // 后面各厂商默认不同，不去比较，避免把已可用的配置改坏。
                let compact = cur.to_uppercase().replace(' ', "");
                if compact.contains("+CNMI:2,1,") || compact.contains("+CNMI:2,1") {
                    return Ok(true);
                }
                match p.command("AT+CNMI=2,1,0,2,0", t) {
                    Ok(r) if is_ok(&r) => Ok(true),
                    Ok(r) => {
                        log::debug!(
                            "模组 id={}：AT+CNMI 未被接受（{}），/api 主动读短信仍可用",
                            self.id,
                            r.trim()
                        );
                        Ok(false)
                    }
                    Err(e) => {
                        log::debug!("模组 id={}：AT+CNMI 设置失败：{e}", self.id);
                        Ok(false)
                    }
                }
            })
            .unwrap_or(false);
        if armed {
            self.sms_urc_ready.store(true, Ordering::Relaxed);
        }
    }

    /// 删一条短信（按存储位置）。
    pub fn delete_sms(&self, index: &str) -> error::Result<()> {
        if index.trim().is_empty() || !index.trim().chars().all(|c| c.is_ascii_digit()) {
            return Err(msg("存储位置必须是数字"));
        }
        let resp = self.with_at_prio(Prio::Bulk, |p| {
            p.command(
                &format!("AT+CMGD={}", index.trim()),
                Duration::from_secs(10),
            )
        })?;
        if is_ok(&resp) {
            Ok(())
        } else {
            Err(msg(format!("删除第 {index} 条失败：{}", resp.trim())))
        }
    }

    /// 把一条短信标成已读（按存储位置）。
    ///
    /// 3GPP 的口径就是「读一次即已读」：`AT+CMGR=<index>` 成功返回后，模组的未读
    /// 状态就清掉了（没有单独的"标已读"指令）。列表/角标由调用方重读后推送。
    pub fn mark_sms_read(&self, index: &str) -> error::Result<()> {
        if index.trim().is_empty() || !index.trim().chars().all(|c| c.is_ascii_digit()) {
            return Err(msg("存储位置必须是数字"));
        }
        let resp = self.with_at_prio(Prio::Bulk, |p| {
            p.command(&format!("AT+CMGR={}", index.trim()), self.cmd_timeout)
        })?;
        if is_ok(&resp) {
            Ok(())
        } else {
            Err(msg(format!("读取第 {index} 条失败：{}", resp.trim())))
        }
    }

    /// 删全部短信（`AT+CMGD=1,4`）。
    pub fn delete_all_sms(&self) -> error::Result<()> {
        let resp = self.with_at_prio(Prio::Bulk, |p| {
            p.command("AT+CMGD=1,4", Duration::from_secs(30))
        })?;
        if is_ok(&resp) {
            Ok(())
        } else {
            Err(msg(format!("删除全部短信失败：{}", resp.trim())))
        }
    }

    /// 切换短信存储区（读/写/接收三处一起切），并回读确认。
    ///
    /// 回读是必须的：实测有些模组（EM05）刚下发时会短暂报成 MT，得让界面看到真值。
    /// 把配置里的存储区偏好应用到模组（每个会话最多成功一次；失败只记日志）。
    pub(crate) fn apply_sms_memory_pref(&self) {
        let pref = self.sms_mem_pref.lock().unwrap().clone();
        if pref.is_empty() {
            return;
        }
        if self.sms_mem_active.lock().unwrap().as_deref() == Some(pref.as_str()) {
            return;
        }
        match self.set_sms_memory(&pref) {
            Ok(st) => {
                log::info!("短信存储区已按配置切到 {}（[sms] sms_memory）", st.current);
            }
            Err(e) => {
                // 不把「偏好在固件上不支持」升级成读短信失败：沿用当前存储区即可
                log::warn!("应用 [sms] sms_memory={pref} 失败，沿用当前存储区: {e}");
                *self.sms_mem_active.lock().unwrap() = Some(String::new());
            }
        }
    }

    pub fn set_sms_memory(&self, mem: &str) -> error::Result<SmsStorage> {
        let m = mem.trim().to_uppercase();
        if !valid_mem(&m) {
            return Err(msg(format!("不支持的存储区 {mem}（只认 SM / ME / MT）")));
        }
        let resp = self.with_at_prio(Prio::Bulk, |p| {
            p.command(
                &format!("AT+CPMS=\"{m}\",\"{m}\",\"{m}\""),
                Duration::from_secs(5),
            )
        })?;
        if !is_ok(&resp) {
            return Err(msg(format!("切换存储区失败：{}", resp.trim())));
        }
        let back = self.with_at_prio(Prio::Bulk, |p| p.command("AT+CPMS?", self.cmd_timeout))?;
        let st = parse_storage(&back).ok_or_else(|| msg("切换后回读存储区失败"))?;
        // 六字段固件不回区名：用刚下发的值记「已生效」，否则每次读短信都会重切一遍
        let active = if st.current.is_empty() {
            m.clone()
        } else {
            st.current.to_uppercase()
        };
        *self.sms_mem_active.lock().unwrap() = Some(active);
        Ok(st)
    }
}

/// 提交一片 PDU：按模组系列选一次性或标准两段式。
///
/// MT5700 的一次性形态被**本地**命令层拒绝（`ERROR` / `+CME ERROR`）时，PDU 还没
/// 进入网络侧，换标准两段式重试一次不构成重复投递；`+CMS ERROR`（网络侧已拒）与
/// 超时（结果不明）一律原样返回，由调用方停手。
fn submit_pdu_part(
    p: &mut super::super::at::AtPort,
    part: &SubmitPart,
    form: PduSubmitForm,
) -> error::Result<String> {
    match form {
        PduSubmitForm::TwoStep => submit_two_step(p, part),
        PduSubmitForm::OneShot => {
            // `\\r` 在 Rust 源里是「反斜杠 + r」两个字符，正是 MT5700 要的分隔符。
            let frame = one_shot_frame(part);
            p.write_raw(&frame)?;
            let resp = p.read_response(SEND_TIMEOUT)?;
            if is_ok(&resp) || !is_local_reject(&resp) {
                return Ok(resp);
            }
            log::info!("短信提交：一次性形态被模组本地拒绝，退回标准两段式重试一次");
            let _ = p.write_raw("\u{1b}");
            submit_two_step(p, part)
        }
    }
}

/// MT5700 的一次性提交帧（字面 `\r` 分隔，末尾真 CR 收尾）。
fn one_shot_frame(part: &SubmitPart) -> String {
    format!("AT+CMGS={}\\r{}\r", part.tpdu_length, part.pdu)
}

/// 标准 3GPP 两段式：`AT+CMGS=<len>` → 等 `>` → PDU + Ctrl-Z。
fn submit_two_step(
    p: &mut super::super::at::AtPort,
    part: &SubmitPart,
) -> error::Result<String> {
    p.write_raw(&format!("AT+CMGS={}\r", part.tpdu_length))?;
    let prompt = p.read_until_marker(">", SMS_PROMPT_TIMEOUT)?;
    if !prompt.contains('>') {
        // 没等到提示符就写 PDU 会被模组当成一条新 AT 命令，回一个无关的 ERROR
        return Err(msg("模组没给出发送提示符（>），短信未发出"));
    }
    p.write_raw(&format!("{}\u{1a}", part.pdu))?;
    p.read_response(SEND_TIMEOUT)
}

/// 模组是否在**本地命令解析层**拒绝了这次提交（PDU 尚未进网络侧）。
fn is_local_reject(resp: &str) -> bool {
    if resp.to_uppercase().contains("+CMS ERROR") {
        return false;
    }
    error_line(resp).is_some()
}

/// 把一次失败的提交写成给人看的一句话（区分「被拒」与「结果不明」）。
fn pdu_send_failure(index: usize, total: usize, resp: &str) -> String {
    let detail = resp.trim();
    let detail = if detail.is_empty() {
        "(无应答)"
    } else {
        detail
    };
    let reason = if error_line(resp).is_some() {
        "被模组拒绝"
    } else {
        "未收到模组确认（可能已发出，请勿重复发送）"
    };
    format!(
        "第 {}/{} 段{reason}（已成功 {}/{} 段）：{detail}",
        index + 1,
        total,
        index,
        total
    )
}

/// 按单条容量切分正文。
///
/// ## 计费单位不是「字符」
///
/// - UCS2：一条 70 个 **UTF-16 单元**（`+CMGS` 的长度按 UCS2 字节数算 = 单元×2）。
///   一个 emoji 是 1 个 `char`、却是 **2 个单元**；按 `chars()` 切 70 个 emoji
///   实际发出 140 单元 / 280 字节，模组必然拒发或截断。也不能在代理对中间切。
/// - GSM 7bit：一条 160 **septet**，`{ } [ ] \ | ^ ~ €` 这些扩展字符各占 2 个
///   septet（`ESC` + 基字符），按字符数切同样会超。
///
/// 这里按真实计费单位累计；放不下就换下一段（不会把代理对切开，因为
/// `chars()` 的每个元素就是一个完整码点，宽度按 `len_utf16()` 计）。
pub fn split_content(content: &str, ucs2: bool) -> Vec<String> {
    let limit = if ucs2 { UCS2_LIMIT } else { ASCII_LIMIT };
    if content.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut units = 0usize;
    for ch in content.chars() {
        let w = if ucs2 { ch.len_utf16() } else { gsm7_units(ch) };
        if units + w > limit && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            units = 0;
        }
        cur.push(ch);
        units += w;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 一个字符在 GSM 7bit 里的 septet 数（扩展表字符 = 2）。
fn gsm7_units(ch: char) -> usize {
    match ch {
        '{' | '}' | '[' | ']' | '\\' | '|' | '^' | '~' | '€' => 2,
        _ => 1,
    }
}

/// 字符串 → UTF-16BE 十六进制（UCS2 模式下的地址与正文都要这么写）。
pub fn utf16_hex(s: &str) -> String {
    s.encode_utf16()
        .map(|u| format!("{u:04X}"))
        .collect::<Vec<_>>()
        .join("")
}

/// 字符串 → UTF-16BE 字节（PDU 里 UCS2 正文的编码形式）。
pub fn utf16_bytes(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

/// GSM7 单条上限（septet 数）；UCS2 单条上限 70 个 UTF-16 单元（140 字节）。
const GSM7_PDU_LIMIT: usize = 160;
const UCS2_PDU_UNITS: usize = 70;
/// 带 UDH 时每段的正文容量（153 + 7 个 UDH septet = 160；67 + 3 个 UCS2 码元 = 70）。
const GSM7_CONCAT_LIMIT: usize = 153;
const UCS2_CONCAT_UNITS: usize = 67;
/// TP-UD 的字节上限（TS 23.040：140 octets）。
const UD_MAX_OCTETS: usize = 140;
/// 8 位连接头 UDH：UDHL + IEI + IEDL + ref + total + seq = 6 字节。
const CONCAT_UDH_LEN: usize = 6;

/// 一片待提交的 SMS-SUBMIT。
#[derive(Debug, Clone)]
pub struct SubmitPart {
    /// 完整 PDU（含 SMSC 字段 `00`）的十六进制串。
    pub pdu: String,
    /// `AT+CMGS` 要的长度：**不含** SMSC 字段的 TPDU 字节数。
    pub tpdu_length: usize,
    /// 当前段序号（1 起）。
    pub part_number: u8,
    /// 总段数。
    pub parts_count: u8,
}

/// 单个字符在 GSM7 里占几个 septet（扩展字符是 2）。
fn gsm7_cost(c: char) -> usize {
    if GSM7_EXT.iter().any(|(_, ch)| *ch == c) {
        2
    } else {
        1
    }
}

/// 按给定容量切分正文（成本函数决定每个字符占多少单位）。
fn split_with_limit(content: &str, limit: usize, cost: fn(char) -> usize) -> Vec<String> {
    let chars: Vec<char> = content.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut used = 0usize;
    for c in chars {
        let c_cost = cost(c);
        // 单个字符就超限时也要能发出去：先落地当前段，再单独起一段
        if used + c_cost > limit && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            used = 0;
        }
        cur.push(c);
        used += c_cost;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 按单条容量切分正文（PDU 模式，按**真实占用的 septet / UTF-16 单元**切）。
///
/// 与文本模式的 `split_content` 的区别：这里按实际容量算 ——
/// GSM7 的扩展字符占 2 个 septet、emoji 占 2 个 UTF-16 单元，
/// 按字符数切会超出单条上限，模组要么拒发要么静默截断。
///
/// 这里算的是**单条**容量（160 / 70）；长短信的实际分段由
/// [`build_submit_parts`] 按 UDH 扣除后的容量重切。
#[cfg(test)]
pub fn split_content_for_pdu(content: &str) -> Vec<String> {
    if string_to_gsm7(content).is_some() {
        split_with_limit(content, GSM7_PDU_LIMIT, gsm7_cost)
    } else {
        split_with_limit(content, UCS2_PDU_UNITS, char::len_utf16)
    }
}

/// 构造 UDH 的 8 位连接头（IEI=0x00）。
fn concat_udh(reference: u8, total: u8, seq: u8) -> Vec<u8> {
    vec![
        (CONCAT_UDH_LEN - 1) as u8, // UDHL：不含自身
        0x00,                       // IEI：8 位参考号的连接头
        0x03,                       // IEDL
        reference,
        total,
        seq,
    ]
}

/// 把 UDH 字节摊成 LSB-first 的 septet 序列（48 bit → 7 个 septet，末位补 0）。
///
/// GSM7 的 UDH 与正文共享同一条比特流：`pack7` 之前先把 UDH 转成 septet，
/// 它自然占据前 7 个 septet（第 7 个的最高位就是规范要求的填充位）。
fn udh_as_septets(udh: &[u8]) -> Vec<u8> {
    let n = (udh.len() * 8).div_ceil(7);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let bit = i * 7;
        let (idx, off) = (bit / 8, bit % 8);
        let mut v = 0u16;
        if idx < udh.len() {
            v = (udh[idx] as u16) >> off;
        }
        if off > 0 && idx + 1 < udh.len() {
            v |= (udh[idx + 1] as u16) << (8 - off);
        }
        out.push((v & 0x7F) as u8);
    }
    out
}

/// GSM7 + UDH：把 UDH 与正文拼成同一条 septet 流再压缩。
///
/// 返回 `(压缩后的 UD, TP-UDL)`；UDL 计的是 septet 总数（含 UDH 与填充位）。
fn pack7_with_udh(udh: &[u8], seps: &[u8]) -> (Vec<u8>, usize) {
    let mut all = udh_as_septets(udh);
    all.extend_from_slice(seps);
    (pack7(&all), all.len())
}

/// 8 位连接头参考号（1..=255 循环；同一收件人的短窗口内不撞号即可）。
fn next_concat_reference() -> u8 {
    static NEXT: AtomicU8 = AtomicU8::new(1);
    let mut cur = NEXT.load(Ordering::Relaxed);
    loop {
        // u8 的上界就是 255：`cur >= 255` 等价于 `cur == 255`（clippy 会提示）。
        let next = if cur == u8::MAX { 1 } else { cur + 1 };
        match NEXT.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return cur,
            Err(actual) => cur = actual,
        }
    }
}

/// 构造 SMS-SUBMIT PDU（SMSC 长度置 0 → 使用模组内默认短信中心）。
///
/// 返回 `(十六进制 PDU, TPDU 字节数)`。注意 `AT+CMGS=<n>` 要的是 **TPDU
/// 字节数**，不含前导的 SMSC 长度字节 —— 多算一个字节模组会一直等数据。
///
/// 编码自适应：全文能塞进 GSM 7-bit 表就走 7-bit（更省、单条 160 字符），
/// 否则回落 UCS2（中文必然走这条）。
#[cfg(test)]
pub fn build_submit_pdu(number: &str, text: &str) -> Result<(String, usize), String> {
    build_single_pdu(number, text, None)
}

/// 按段构造要发出去的 SMS-SUBMIT（超长自动加 UDH 连接头）。
///
/// 单条能装下就不带 UDH；超过单条容量后按 153 septet / 67 个 UTF-16 单元
/// 重切，并给每段加同一个 8 位参考号 —— 接收端据此还原成长短信。
pub fn build_submit_parts(number: &str, text: &str) -> Result<Vec<SubmitPart>, String> {
    if text.is_empty() {
        return Err("短信内容为空".to_string());
    }
    let gsm7 = string_to_gsm7(text).is_some();
    let (limit, cost): (usize, fn(char) -> usize) = if gsm7 {
        (GSM7_PDU_LIMIT, gsm7_cost)
    } else {
        (UCS2_PDU_UNITS, char::len_utf16)
    };
    let mut chunks = split_with_limit(text, limit, cost);
    let concat = chunks.len() > 1;
    if concat {
        let (limit, cost) = if gsm7 {
            (GSM7_CONCAT_LIMIT, gsm7_cost as fn(char) -> usize)
        } else {
            (UCS2_CONCAT_UNITS, char::len_utf16 as fn(char) -> usize)
        };
        chunks = split_with_limit(text, limit, cost);
    }
    if chunks.len() > 255 {
        return Err("短信过长，超过 255 段拼接上限".to_string());
    }
    let total = chunks.len() as u8;
    let reference = next_concat_reference();
    let mut out = Vec::with_capacity(chunks.len());
    for (i, chunk) in chunks.iter().enumerate() {
        let udh = if concat {
            Some(concat_udh(reference, total, (i + 1) as u8))
        } else {
            None
        };
        let (pdu, tpdu_length) = build_single_pdu(number, chunk, udh.as_deref())?;
        out.push(SubmitPart {
            pdu,
            tpdu_length,
            part_number: (i + 1) as u8,
            parts_count: total,
        });
    }
    Ok(out)
}

/// 去掉号码里的分隔符（空格、`-`、`(`、`)`、`.`、`/`）。
///
/// 页面上常见的输入是 `+86 138-0013-8000` / `(13800138000)` 这类写法，
/// PDU 与文本模式都要的是纯数字，先归一化再判断格式才不会误判。
pub fn strip_phone_separators(raw: &str) -> String {
    raw.chars()
        .filter(|c| !matches!(c, ' ' | '\t' | '-' | '(' | ')' | '.' | '/'))
        .collect()
}

/// 归一化收件号码，返回 `(TP-DA 类型, 数字串)`。
///
/// 规则（TS 23.003 / 23.040，与 `luci-app-mt5700/docs/sms-at-protocol.md` 同口径）：
/// 1. 去分隔符；
/// 2. `00` 开头且后面还够一个号码 ⇒ 视为手写的国际接入码，去掉并转国际格式；
/// 3. `+` 开头 ⇒ 国际格式（`0x91`）；
/// 4. 不带 `+` 的 `86` + 11 位手机号（国内常见抄写方式）⇒ 按国际格式；
/// 5. 不带 `+` 的 11 位 `1` 开头手机号 ⇒ 自动补 `86` 并转国际格式
///    （用户只写 `13800138000` 是绝大多数输入，直接按 0x81 发会被很多模组拒收）；
/// 6. 其余保持国内格式（`0x81`），数字长度 2..=20。
pub fn normalize_destination(raw: &str) -> Result<(u8, String), String> {
    let s = strip_phone_separators(raw.trim());
    if s.is_empty() {
        return Err("收件号码不能为空".to_string());
    }
    let mut international = s.starts_with('+');
    let mut digits = if international {
        s[1..].to_string()
    } else {
        s.clone()
    };
    // 手写的国际接入码：`008613800138000`
    if !international {
        if let Some(rest) = digits.strip_prefix("00") {
            if rest.len() >= 7 && rest.chars().all(|c| c.is_ascii_digit()) {
                digits = rest.to_string();
                international = true;
            }
        }
    }
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err("收件号码格式无效（只允许数字与 +、-、空格、括号）".to_string());
    }
    // 不带 + 的 `8613800138000`：国内抄写习惯，仍按国际格式
    if !international && digits.len() == 13 && digits.starts_with("86") {
        international = true;
    }
    // 裸写的 11 位手机号 ⇒ 补中国区号
    if !international && digits.len() == 11 && digits.starts_with('1') {
        digits = format!("86{digits}");
        international = true;
    }
    if digits.len() < 2 || digits.len() > 20 {
        return Err(format!(
            "收件号码长度无效（{} 位，需 2~20 位）",
            digits.len()
        ));
    }
    Ok((if international { 0x91 } else { 0x81 }, digits))
}

/// 构造单条 SMS-SUBMIT；`udh` 非空时写 TP-UDHI 并按规范前置连接头。
fn build_single_pdu(
    number: &str,
    text: &str,
    udh: Option<&[u8]>,
) -> Result<(String, usize), String> {
    // 号码统一归一化（分隔符 / 00 / 裸 11 位手机号 / 国际格式判定见上）
    let (addr_type, digits) = normalize_destination(number)?;

    // 地址按数字成对交换，奇数位末字节高半字节填 0xF
    let chars: Vec<char> = digits.chars().collect();
    let mut addr_bytes = Vec::new();
    let mut k = 0usize;
    while k < chars.len() {
        let hi = chars[k].to_digit(10).unwrap_or(0) as u8;
        let lo = chars.get(k + 1).and_then(|c| c.to_digit(10)).unwrap_or(0xF) as u8;
        addr_bytes.push((lo << 4) | hi);
        k += 2;
    }

    let mut first_octet = 0x01u8; // SMS-SUBMIT，无有效期
    if udh.is_some() {
        first_octet |= 0x40; // TP-UDHI
    }
    let mut tpdu: Vec<u8> = vec![
        first_octet,
        0x00,               // TP-MR
        digits.len() as u8, // 地址长度（数字个数）
        addr_type,
    ];
    tpdu.extend_from_slice(&addr_bytes);
    tpdu.push(0x00); // TP-PID

    let ud: Vec<u8>;
    let udl: usize;
    match (string_to_gsm7(text), udh) {
        (Some(septets), Some(u)) => {
            tpdu.push(0x00); // TP-DCS: 7-bit
            let (packed, seps) = pack7_with_udh(u, &septets);
            ud = packed;
            udl = seps;
        }
        (Some(septets), None) => {
            tpdu.push(0x00); // TP-DCS: 7-bit
            udl = septets.len();
            ud = pack7(&septets);
        }
        (None, _) => {
            let mut body = Vec::with_capacity(udh.map_or(0, |u| u.len()) + text.len() * 2);
            if let Some(u) = udh {
                body.extend_from_slice(u);
            }
            body.extend_from_slice(&utf16_bytes(text));
            tpdu.push(0x08); // TP-DCS: UCS2
            udl = body.len();
            ud = body;
        }
    }
    if ud.len() > UD_MAX_OCTETS {
        return Err(format!(
            "单段内容过长（{} 字节，上限 {UD_MAX_OCTETS}）",
            ud.len()
        ));
    }
    tpdu.push(udl as u8); // TP-UDL
    tpdu.extend_from_slice(&ud);

    // 最终 PDU = 00（SMSC 长度 0） + TPDU
    let mut full = vec![0x00u8];
    full.extend_from_slice(&tpdu);
    Ok((hex_string(&full), tpdu.len()))
}

/// 解析 `AT+CPMS?` 应答。
///
/// 两种形态都认：
///   · 带区名：`+CPMS: "SM",3,30,"SM",3,30,"SM",3,30`；
///   · 只有六个数字：`+CPMS: 3,50,3,50,1,30`（FM350 部分固件不带区名，
///     顺序是 `<used1>,<total1>,<used2>,<total2>,<used3>,<total3>`）。
///
/// 六字段形态下区名留空 —— 用量是真实的，只是名字缺失；不去猜 SM/ME，
/// 猜错会让用户以为短信存在另一个区里。个别固件回 `^CPMS:`，同样接受。
pub fn parse_storage(resp: &str) -> Option<SmsStorage> {
    let line = resp
        .lines()
        .find(|l| l.to_uppercase().contains("CPMS:"))?;
    let up = line.to_uppercase();
    let idx = up.find("CPMS:")? + "CPMS:".len();
    let f = crate::modem::at::csv(&line[idx..]);
    let at = |i: usize| f.get(i).and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);

    // FM350：六个纯数字，三组 used/total，没有区名
    if f.len() >= 6 && f[0].parse::<i32>().is_ok() && f[2].parse::<i32>().is_ok() {
        return Some(SmsStorage {
            mem1: String::new(),
            mem1_used: at(0),
            mem1_total: at(1),
            mem2: String::new(),
            mem2_used: at(2),
            mem2_total: at(3),
            mem3: String::new(),
            mem3_used: at(4),
            mem3_total: at(5),
            current: String::new(),
            raw: line.trim().to_string(),
            ..Default::default()
        });
    }

    if f.len() < 6 {
        return None;
    }
    let mut st = SmsStorage {
        mem1: f[0].clone(),
        mem1_used: at(1),
        mem1_total: at(2),
        mem2: f[3].clone(),
        mem2_used: at(4),
        mem2_total: at(5),
        current: f[0].to_uppercase(),
        raw: line.trim().to_string(),
        ..Default::default()
    };
    if f.len() >= 9 {
        st.mem3 = f[6].clone();
        st.mem3_used = at(7);
        st.mem3_total = at(8);
    }
    Some(st)
}

/// 解析 `AT+CPMS=?`：`+CPMS: ("ME","MT","SM"),(...)` → 去重后的存储区名。
pub fn parse_cpms_supported(resp: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in resp.lines() {
        let up = line.to_uppercase();
        let Some(i) = up.find("CPMS:") else { continue };
        for tok in line[i..].split('"').skip(1).step_by(2) {
            let m = tok.trim().to_uppercase();
            if m.is_empty() || out.contains(&m) {
                continue;
            }
            out.push(m);
        }
    }
    out
}

// ====================== 文本模式正文还原 ======================

/// 尝试把 UCS2 十六进制内容还原为可读文本。
///
/// 纯数字短信本身就是合法十六进制串，因此三重判据全满足才还原：
/// 长度是 4 的倍数且 ≥ 8、每个码元高字节落在真实文本范围、解出的文本含 CJK。
pub fn decode_sms_text(s: &str) -> String {
    let s = s.trim();
    if s.len() < 8 || s.len() % 4 != 0 || !is_hex_only(s) {
        return s.to_string();
    }
    let mut units = Vec::with_capacity(s.len() / 4);
    for i in (0..s.len()).step_by(4) {
        let Ok(v) = u16::from_str_radix(&s[i..i + 4], 16) else {
            return s.to_string();
        };
        if !ucs2_high_byte_plausible(v) {
            return s.to_string();
        }
        units.push(v);
    }
    let text = String::from_utf16_lossy(&units);
    if !contains_cjk(&text) {
        return s.to_string();
    }
    text
}

/// 码元高字节是否像真实文本（白名单越窄，"纯数字被误当十六进制"的概率越低）。
fn ucs2_high_byte_plausible(sym: u16) -> bool {
    match (sym >> 8) as u8 {
        0x00 | 0x20 | 0xFF => true,
        0x30..=0x33 => true, // CJK 标点 / 假名
        0x4E..=0x9F => true, // 中日韩统一表意文字
        _ => false,
    }
}

/// 是否含中日韩字符。
fn contains_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        let r = c as u32;
        matches!(r,
            0x2E80..=0x2EFF
            | 0x3000..=0x303F
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一条 SMS-DELIVER：发件人 13800138000，UCS2 正文「你好」，时间 25/04/29,10:56:44+32。
    const DELIVER_UCS2: &str = "00000B813108108300F0000852409201654423044F60597D";

    #[test]
    fn decode_deliver_ucs2() {
        let (s, ci) = decode_pdu(DELIVER_UCS2).unwrap();
        assert_eq!(s.number, "13800138000");
        assert_eq!(s.timestamp, "25/04/29,10:56:44+32");
        assert_eq!(s.content, "你好");
        assert_eq!(ci.total, 0);
    }

    #[test]
    fn decode_deliver_international_number() {
        // 同一条，改 TON=91（国际号）→ 号码带 +
        let pdu = DELIVER_UCS2.replace("0B8131", "0B9131");
        let (s, _) = decode_pdu(&pdu).unwrap();
        assert_eq!(s.number, "+13800138000");
    }

    #[test]
    fn decode_intl_submit_pdu() {
        // 参考向量：+8613800138000 + UCS2「测试」
        let (s, _) = decode_pdu("0011000D91683108108300F00008AA046D4B8BD5").unwrap();
        assert_eq!(s.number, "+8613800138000");
        assert_eq!(s.content, "测试");
    }

    #[test]
    fn parse_pdu_list_pairs_header_and_body() {
        let resp = format!(
            "+CMGL: 1,0,,159\r\n{DELIVER_UCS2}\r\n+CMGL: 3,1,,159\r\n{DELIVER_UCS2}\r\n\r\nOK\r\n"
        );
        let (list, concat) = parse_pdu_list(&resp);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].index, "1");
        assert_eq!(list[0].status, "0");
        assert_eq!(list[0].content, "你好");
        assert_eq!(list[1].status, "1");
        assert!(concat.is_empty());
    }

    #[test]
    fn pdu_list_skips_urc_lines() {
        let resp = format!("^RSSI: 20\r\n+CMGL: 2,0,,159\r\n{DELIVER_UCS2}\r\n+OK\r\n");
        let (list, _) = parse_pdu_list(&resp);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].index, "2");
        assert_eq!(list[0].content, "你好");
    }

    #[test]
    fn pdu_list_drops_undecodable_status_report() {
        // 已发送区里混着 SMS-STATUS-REPORT（MTI=2，本解码器不认）。
        // 不能留一条空 Sms —— 页面上会是「没号码没正文」的鬼条目，还会带偏长短信分组。
        let resp = format!(
            "+CMGL: 1,0,,25\r\n00020007916831081000F050\r\n+CMGL: 2,0,,25\r\n{DELIVER_UCS2}\r\n\r\nOK\r\n"
        );
        let (list, concat) = parse_pdu_list(&resp);
        assert_eq!(list.len(), 1, "状态报告必须被丢掉，只剩能解的那条");
        assert_eq!(list[0].index, "2");
        assert_eq!(list[0].content, "你好");
        assert!(concat.is_empty());
        // 拼接表也不能被状态报告污染（它的 UDH 偏移和 DELIVER 不一样）
        let resp2 = "+CMGL: 1,0,,25\r\n00020007916831081000F050\r\nOK\r\n".to_string();
        assert!(parse_pdu_concat_list(&resp2).is_empty());
    }

    #[test]
    fn phone_normalization_covers_real_inputs() {
        // 国际格式
        assert_eq!(
            normalize_destination("+8613800138000").unwrap(),
            (0x91, "8613800138000".into())
        );
        // 抄写时带的分隔符全部剥掉
        assert_eq!(
            normalize_destination("+86 138-0013-8000").unwrap(),
            (0x91, "8613800138000".into())
        );
        assert_eq!(
            normalize_destination("(0755) 1234-5678").unwrap(),
            (0x81, "075512345678".into())
        );
        // 手写的国际接入码
        assert_eq!(
            normalize_destination("008613800138000").unwrap(),
            (0x91, "8613800138000".into())
        );
        // 不带 + 的 86 开头（国内抄写习惯）
        assert_eq!(
            normalize_destination("8613800138000").unwrap(),
            (0x91, "8613800138000".into())
        );
        // 裸写的 11 位手机号 ⇒ 自动补 86
        assert_eq!(
            normalize_destination("13800138000").unwrap(),
            (0x91, "8613800138000".into())
        );
        // 10086 这类服务号保持国内格式
        assert_eq!(normalize_destination("10086").unwrap(), (0x81, "10086".into()));
        // 非法输入
        assert!(normalize_destination("").is_err());
        assert!(normalize_destination("   ").is_err());
        assert!(normalize_destination("+8613800abc").is_err());
        assert!(normalize_destination("12").is_ok());
        assert!(normalize_destination(&"1".repeat(21)).is_err());
        // 归一化是幂等的（发送前外部已清洗过一次也不会变样）
        let once = normalize_destination("13800138000").unwrap().1;
        assert_eq!(normalize_destination(&once).unwrap().1, once);
    }

    #[test]
    fn build_submit_pdu_accepts_loose_phone() {
        // 带分隔符与裸手机号必须解出同一个地址字节串
        let (a, _) = build_submit_pdu("+86 138-0013-8000", "Hi").unwrap();
        let (b, _) = build_submit_pdu("13800138000", "Hi").unwrap();
        assert_eq!(a, b, "号码归一化后 PDU 必须一致");
        // 13 位地址 + 国际类型 91
        assert!(a.starts_with("0001000D91"), "{a}");
    }

    #[test]
    fn text_mode_list_and_ucs2_content() {
        let resp = "+CMGL: 1,\"REC UNREAD\",\"+8613800138000\",,\"25/04/29,10:56:44+32\"\r\n4F60597D\r\n+CMGL: 2,\"REC READ\",\"10086\",,\"25/04/29,10:57:00+32\"\r\n余额 10 元\r\n\r\nOK\r\n";
        let list = parse_sms_list(resp);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].index, "1");
        assert_eq!(list[0].status, "REC UNREAD");
        assert_eq!(list[0].number, "+8613800138000");
        assert_eq!(list[0].timestamp, "25/04/29,10:56:44+32");
        assert_eq!(list[0].content, "你好");
        assert_eq!(list[1].content, "余额 10 元");
    }

    #[test]
    fn pure_digit_content_is_not_decoded_as_hex() {
        assert_eq!(decode_sms_text("12345678"), "12345678");
        assert_eq!(decode_sms_text("4F60597D"), "你好");
        assert_eq!(decode_sms_text("hi"), "hi");
    }

    #[test]
    fn gsm7_encode_roundtrips_with_decode() {
        // 编解码必须互为逆运算，否则「自己能解的短信自己发不出去」
        for s in ["Hi", "hello world", "A€B", "x[y]z", "£100 @ 50%"] {
            let seps = string_to_gsm7(s).unwrap_or_else(|| panic!("{s} 应可 GSM7 编码"));
            assert_eq!(decode_gsm7(&seps), s, "{s} 往返失败");
        }
    }

    #[test]
    fn gsm7_encode_rejects_non_gsm7_text() {
        // 中文与 emoji 不在默认/扩展表里，必须返回 None 让调用方改走 UCS2
        assert!(string_to_gsm7("你好").is_none());
        assert!(string_to_gsm7("ok😀").is_none());
    }

    #[test]
    fn pack7_is_inverse_of_unpack7bit() {
        let seps: Vec<u8> = (0..160).map(|i| (i % 128) as u8).collect();
        let packed = pack7(&seps);
        assert_eq!(unpack7bit(&packed, seps.len()), seps);
        // 短序列同样要自洽
        let short = vec![0x48u8, 0x49, 0x4A];
        assert_eq!(unpack7bit(&pack7(&short), 3), short);
    }

    #[test]
    fn build_submit_pdu_shape() {
        let (pdu, len) = build_submit_pdu("+8613800138000", "Hi").unwrap();
        // SMSC 长度字节必须是 00
        assert!(pdu.starts_with("00"), "{pdu}");
        // AT+CMGS 要的字节数不含 SMSC 那一个字节
        assert_eq!(pdu.len() / 2, len + 1, "{pdu}");
        // TPDU 头部：01(SMS-SUBMIT) 00(TP-MR) 0D(13 位) 91(国际)
        assert!(pdu.starts_with("0001000D91"), "{pdu}");
    }

    #[test]
    fn build_submit_pdu_uses_ucs2_for_chinese() {
        let (pdu, len) = build_submit_pdu("8613800138000", "测试").unwrap();
        // 国内号码（无 +、非 86 开头时才 0x81；这里 86 开头仍是国际格式）
        let b = hex_to_bytes(&pdu).unwrap();
        // TP-DCS = 0x08
        assert!(b.contains(&0x08), "{pdu}");
        assert_eq!(pdu.len() / 2, len + 1);
        // 中文 4 字节 UCS2 负载
        assert_eq!(b[b.len() - 4..], [0x6D, 0x4B, 0x8B, 0xD5]);
    }

    #[test]
    fn build_submit_pdu_rejects_bad_number() {
        assert!(build_submit_pdu("", "x").is_err());
        assert!(build_submit_pdu("+8613800abc", "x").is_err());
    }

    #[test]
    fn split_for_pdu_respects_real_capacity() {
        // 纯 ASCII：单条 160 字符
        let long: String = "a".repeat(400);
        let parts = split_content_for_pdu(&long);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts.iter().map(|p| p.len()).sum::<usize>(), 400);

        // 扩展字符占 2 个 septet：81 个 '€' 就该分成两条
        let euros: String = "€".repeat(81);
        let parts = split_content_for_pdu(&euros);
        assert_eq!(parts.len(), 2);
        assert!(string_to_gsm7(&parts[0]).unwrap().len() <= 160);

        // 中文按 UTF-16 单元切：单条 70 单元
        let zh: String = "中".repeat(200);
        let parts = split_content_for_pdu(&zh);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].chars().count(), 70);

        // emoji 占 2 个单元，不得按 1 个算
        let emo: String = "😀".repeat(40);
        let parts = split_content_for_pdu(&emo);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].encode_utf16().count(), 70);
    }

    #[test]
    fn text_split_uses_utf16_units_not_chars() {
        // 文本模式只负责「单条」；超出必须被识别成多段（调用方改走 PDU）。
        // 40 个 emoji = 80 个 UTF-16 单元 > 70，按字符数会误判成一条。
        let emo: String = "😀".repeat(40);
        assert_eq!(split_content(&emo, true).len(), 2);

        // 70 个 emoji = 140 单元 -> 两条，且切点不能落在代理对中间
        let emo70: String = "😀".repeat(70);
        let parts = split_content(&emo70, true);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].encode_utf16().count(), 70);
        assert!(parts.iter().all(|p| p.encode_utf16().count() <= 70));

        // 中文 71 字 -> 2 段；70 字 -> 1 段
        assert_eq!(split_content(&"中".repeat(70), true).len(), 1);
        assert_eq!(split_content(&"中".repeat(71), true).len(), 2);

        // GSM7 扩展字符占 2 septet：81 个 '€' 必须拆
        assert_eq!(split_content(&"€".repeat(81), false).len(), 2);
        assert_eq!(split_content(&"€".repeat(80), false).len(), 1);
    }

    #[test]
    fn split_cmgl_fields_keeps_quoted_commas() {
        let f = split_cmgl_fields("\"REC UNREAD\",\"+86,138\",,159");
        assert_eq!(f[0], "REC UNREAD");
        assert_eq!(f[1], "+86,138");
        assert_eq!(f[2], "");
        assert_eq!(f[3], "159");
    }

    #[test]
    fn status_unread_and_counts() {
        for (st, want) in [
            ("REC UNREAD", true),
            ("\"REC UNREAD\"", true),
            ("REC READ", false),
            ("STO SENT", false),
            ("0", true),
            ("\"0\"", true),
            ("1", false),
            ("", false),
            ("   ", false),
            ("?", false),
        ] {
            assert_eq!(sms_status_unread(st), want, "status={st:?}");
        }
        let list = vec![
            Sms {
                status: "0".into(),
                ..Default::default()
            },
            Sms {
                status: "1".into(),
                ..Default::default()
            },
            Sms {
                status: "REC UNREAD".into(),
                ..Default::default()
            },
            Sms::default(),
        ];
        assert_eq!(count_unread(&list), 2);
        assert_eq!(count_unread(&[]), 0);
    }

    #[test]
    fn storage_parse_and_zero_used_kept() {
        let st = parse_storage("+CPMS: \"SM\",3,30,\"SM\",3,30,\"SM\",3,30\r\nOK\r\n").unwrap();
        assert_eq!(
            (st.mem1.as_str(), st.mem1_used, st.mem1_total),
            ("SM", 3, 30)
        );
        assert_eq!(
            (st.mem2.as_str(), st.mem2_used, st.mem2_total),
            ("SM", 3, 30)
        );
        assert_eq!(
            (st.mem3.as_str(), st.mem3_used, st.mem3_total),
            ("SM", 3, 30)
        );
        assert_eq!(st.current, "SM");

        let st2 = parse_storage("+CPMS: \"ME\",1,100,\"ME\",1,100\r\nOK\r\n").unwrap();
        assert_eq!(st2.mem3, "");
        assert_eq!(st2.mem3_total, 0);
        assert!(parse_storage("OK").is_none());

        // 空收件箱：0 值不能被序列化时丢掉
        let st3 = parse_storage("+CPMS: \"SM\",0,40,\"SM\",0,40,\"SM\",0,40\r\nOK\r\n").unwrap();
        let js = serde_json::to_string(&st3).unwrap();
        for want in [
            "\"mem1_used\":0",
            "\"mem2_used\":0",
            "\"mem3_used\":0",
            "\"mem2_total\":40",
            "\"mem3_total\":40",
        ] {
            assert!(js.contains(want), "缺少 {want}: {js}");
        }

        // current 统一大写
        let st4 = parse_storage("+CPMS: \"me\",1,99,\"me\",1,99\r\n").unwrap();
        assert_eq!(st4.current, "ME");
    }

    #[test]
    fn mem_name_validation_and_supported_list() {
        for m in ["SM", "sm", "ME", "me", "MT", " MT "] {
            assert!(valid_mem(m), "{m} 应通过");
        }
        for m in ["", "SIM", "SM1", "SM\",\"ME", "ME MT", "所有"] {
            assert!(!valid_mem(m), "{m} 应被拒绝");
        }
        let sup = parse_cpms_supported(
            "+CPMS: (\"ME\",\"MT\",\"SM\"),(\"ME\",\"MT\",\"SM\"),(\"ME\",\"MT\",\"SM\")\r\nOK\r\n",
        );
        assert_eq!(sup, vec!["ME", "MT", "SM"]);
        assert!(parse_cpms_supported("ERROR\r\nOK\r\n").is_empty());
    }

    #[test]
    fn sort_newest_first_orders_and_keeps_unknown_last() {
        let mk = |ts: &str, idx: &str| Sms {
            timestamp: ts.into(),
            index: idx.into(),
            ..Default::default()
        };
        let list = vec![
            mk("25/04/29,10:56:44+32", "1"),
            mk("", "2"),
            mk("25/04/30,08:00:00+32", "3"),
            mk("25/13/01,00:00:00+32", "4"),
        ];
        let sorted = sort_newest_first(list);
        let idx: Vec<&str> = sorted.iter().map(|s| s.index.as_str()).collect();
        assert_eq!(idx, vec!["3", "1", "2", "4"]);
        assert_eq!(
            time_key("25/04/29,10:56:44+32"),
            Some(
                2025 * 10_000_000_000
                    + 4 * 100_000_000
                    + 29 * 1_000_000
                    + 10 * 10_000
                    + 56 * 100
                    + 44
            )
        );
        assert_eq!(time_key("nope"), None);
    }

    #[test]
    fn partial_store_merges_across_reads() {
        let mk = |index: &str, _seq: i32, content: &str| Sms {
            index: index.into(),
            status: "0".into(),
            number: "10086".into(),
            timestamp: "25/04/29,10:56:44+32".into(),
            content: content.into(),
            ..Default::default()
        };
        let ci = |seq: i32| ConcatInfo {
            reference: 7,
            total: 3,
            seq,
        };
        let mut store = PartialStore::default();

        // 第一次只到了第 1 段：不能输出（半截正文比不显示更糟）
        let mut c1 = HashMap::new();
        c1.insert("1".to_string(), ci(1));
        let out = store.merge(vec![mk("1", 1, "AAA")], &c1);
        assert!(out.is_empty(), "未集齐时不应输出: {out:?}");

        // 第二次到了第 2、3 段：合并成一条，内容按序号拼接
        let mut c2 = HashMap::new();
        c2.insert("2".to_string(), ci(2));
        c2.insert("3".to_string(), ci(3));
        let out = store.merge(vec![mk("2", 2, "BBB"), mk("3", 3, "CCC")], &c2);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].content, "AAABBBCCC");
        assert_eq!(out[0].parts.len(), 3);
        assert_eq!(out[0].part_total, 3);
        assert_eq!(out[0].index, "1", "父条目的存储位置取第一段");

        // 暂存已清空：再来的同组必须重新集齐（concat 以**存储位置**为键）
        let mut c4 = HashMap::new();
        c4.insert("4".to_string(), ci(1));
        let out = store.merge(vec![mk("4", 1, "X")], &c4);
        assert!(out.is_empty());
    }

    #[test]
    fn partial_store_is_bounded() {
        let mut store = PartialStore::default();
        let mk = |index: &str, _seq: i32, _reference: i32| Sms {
            index: index.into(),
            number: "10086".into(),
            content: "x".into(),
            ..Default::default()
        };
        for r in 0..(PartialStore::CAP as i32 + 5) {
            let mut c = HashMap::new();
            c.insert(
                format!("{r}"),
                ConcatInfo {
                    reference: r,
                    total: 2,
                    seq: 1,
                },
            );
            store.merge(vec![mk(&format!("{r}"), 1, r)], &c);
        }
        assert!(store.sets.len() <= PartialStore::CAP, "暂存必须有上界");
    }

    #[test]
    fn group_long_sms_by_reference() {
        let mk = |index: &str, seq: i32, content: &str| Sms {
            index: index.into(),
            status: "0".into(),
            number: "10086".into(),
            timestamp: "25/04/29,10:56:44+32".into(),
            content: content.into(),
            part_seq: seq,
            ..Default::default()
        };
        let list = vec![mk("1", 1, "abc"), mk("2", 2, "def"), mk("9", 9, "solo")];
        let mut concat = HashMap::new();
        concat.insert(
            "1".to_string(),
            ConcatInfo {
                reference: 7,
                total: 2,
                seq: 1,
            },
        );
        concat.insert(
            "2".to_string(),
            ConcatInfo {
                reference: 7,
                total: 2,
                seq: 2,
            },
        );
        let out = group_sms_concat(list, &concat);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].content, "abcdef");
        assert_eq!(out[0].parts.len(), 2);
        assert_eq!(out[0].part_ref, 7);
        assert_eq!(out[0].part_total, 2);
        assert_eq!(out[0].index, "1");
        assert_eq!(out[1].content, "solo");
        assert!(out[1].parts.is_empty());

        // 只有一段不算分条：清子表但保留 part_total/part_seq
        let mut only = HashMap::new();
        only.insert(
            "1".to_string(),
            ConcatInfo {
                reference: 7,
                total: 2,
                seq: 1,
            },
        );
        let out2 = group_sms_concat(vec![mk("1", 1, "abc")], &only);
        assert_eq!(out2.len(), 1);
        assert!(out2[0].parts.is_empty());
        assert_eq!((out2[0].part_total, out2[0].part_seq), (2, 1));
    }

    #[test]
    fn pdu_time_parsing() {
        assert_eq!(
            pdu_time(&[0x52, 0x40, 0x92, 0x01, 0x65, 0x44, 0x23]),
            "25/04/29,10:56:44+32"
        );
        // 负时区（bit3 为符号位）
        assert_eq!(
            pdu_time(&[0x52, 0x40, 0x92, 0x01, 0x65, 0x44, 0x2B]),
            "25/04/29,10:56:44-32"
        );
        // 非 BCD → 空串（按"时间未知"处理）
        assert_eq!(pdu_time(&[0xFF, 0x40, 0x92, 0x01, 0x65, 0x44, 0x23]), "");
        assert_eq!(pdu_time(&[0x00]), "");
    }

    #[test]
    fn storage_parse_six_numeric_and_caret_prefix() {
        // FM350 部分固件：六个纯数字，无区名
        let st = parse_storage("+CPMS: 3,50,3,50,1,30\r\nOK\r\n").unwrap();
        assert_eq!((st.mem1_used, st.mem1_total), (3, 50));
        assert_eq!((st.mem2_used, st.mem2_total), (3, 50));
        assert_eq!((st.mem3_used, st.mem3_total), (1, 30));
        assert!(st.mem1.is_empty(), "六字段形态不猜区名");
        assert!(st.current.is_empty());

        // 个别固件用 ^CPMS 前缀
        let st = parse_storage("^CPMS: \"ME\",1,100,\"ME\",1,100\r\nOK\r\n").unwrap();
        assert_eq!((st.current.as_str(), st.mem1_used, st.mem1_total), ("ME", 1, 100));
    }

    #[test]
    fn submit_parts_single_has_no_udh() {
        let parts = build_submit_parts("+8613800138000", "Hi").unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!((parts[0].part_number, parts[0].parts_count), (1, 1));
        let b = hex_to_bytes(&parts[0].pdu).unwrap();
        let p = 1 + b[0] as usize;
        assert_eq!(b[p] & 0x40, 0, "单条不应写 TP-UDHI");
        assert_eq!(b[p] & 0x03, 0x01, "必须是 SMS-SUBMIT");
    }

    #[test]
    fn long_gsm7_parts_add_concat_udh_and_roundtrip() {
        let text = "a".repeat(200);
        let parts = build_submit_parts("13800138000", &text).unwrap();
        assert_eq!(parts.len(), 2, "200 septet 应按 153/段拆成 2 段");
        let mut merged = String::new();
        for (i, part) in parts.iter().enumerate() {
            assert_eq!((part.part_number, part.parts_count), ((i + 1) as u8, 2));
            let b = hex_to_bytes(&part.pdu).unwrap();
            let p = 1 + b[0] as usize;
            assert_eq!(b[p] & 0x40, 0x40, "长短信必须写 TP-UDHI");
            // 首段 153 个 a、次段 47 个；UDH 的填充位不能让正文错位
            let (decoded, _) = decode_pdu(&part.pdu).unwrap();
            assert_eq!(decoded.content.len(), if i == 0 { 153 } else { 47 });
            merged.push_str(&decoded.content);
        }
        assert_eq!(merged, text, "UDH 与正文共用比特流后必须仍能逐字还原");
    }

    #[test]
    fn long_ucs2_parts_add_concat_udh_and_roundtrip() {
        let text = "中".repeat(100);
        let parts = build_submit_parts("+8613800138000", &text).unwrap();
        assert_eq!(parts.len(), 2, "100 个 UCS2 单元应按 67/段拆成 2 段");
        let mut merged = String::new();
        for (i, part) in parts.iter().enumerate() {
            let (decoded, _) = decode_pdu(&part.pdu).unwrap();
            assert_eq!(
                decoded.content.chars().count(),
                if i == 0 { 67 } else { 33 }
            );
            let b = hex_to_bytes(&part.pdu).unwrap();
            // UDL = 6 字节 UDH + 正文（67 / 33 字符 × 2 字节）
            let p = 1 + b[0] as usize;
            let addr_len = b[p + 2] as usize;
            // 首字节 + TP-MR + 地址长度/TOA + 号码 + PID + DCS
            let udl_at = p + 4 + addr_len.div_ceil(2) + 2;
            assert_eq!(b[udl_at] as usize, if i == 0 { 140 } else { 72 });
            merged.push_str(&decoded.content);
        }
        assert_eq!(merged, text);
    }

    #[test]
    fn one_shot_frame_uses_literal_backslash_r() {
        let part = SubmitPart {
            pdu: "0011".into(),
            tpdu_length: 2,
            part_number: 1,
            parts_count: 1,
        };
        let f = one_shot_frame(&part);
        assert_eq!(f.matches('\r').count(), 1, "只有末尾是真 CR");
        assert!(f.contains("\\r"), "长度与 PDU 之间必须是字面反斜杠 + r");
        assert!(f.starts_with("AT+CMGS=2\\r0011"), "{f:?}");
    }

    #[test]
    fn fallback_only_on_local_command_errors() {
        // 本地命令解析层：可以换两段式重试
        assert!(is_local_reject("ERROR\r\n"));
        assert!(is_local_reject("+CME ERROR: 3\r\n"));
        // 网络侧拒绝 / 成功 / 超时静默：不能重试
        assert!(!is_local_reject("+CMS ERROR: 500\r\n"));
        assert!(!is_local_reject("+CMGS: 12\r\nOK\r\n"));
        assert!(!is_local_reject("AT+CMGS=19\r\n"));
    }

    #[test]
    fn parses_csca_and_rejects_malformed() {
        let c = parse_csca("+CSCA: \"+8613800100500\",145\r\nOK\r\n").unwrap();
        assert_eq!(c.number, "+8613800100500");
        assert_eq!(c.smsc_type, 145);
        let c2 = parse_csca("+CSCA: \"10086\"\r\nOK").unwrap();
        assert_eq!(c2.number, "10086");
        assert_eq!(c2.smsc_type, 0);
        // 号码里夹引号/逗号/字母都不收，避免拼 AT 时被注入
        assert!(parse_csca("+CSCA: \"123,456\",145").is_none());
        assert!(parse_csca("+CSCA: \"12ab\",145").is_none());
        assert!(parse_csca("ERROR").is_none());
        assert!(valid_smsc_number("+8613800100500"));
        assert!(!valid_smsc_number("+12"));
        assert!(!valid_smsc_number("123 456"));
        assert!(!valid_smsc_number("123\"456"));
        assert!(valid_smsc_type(145));
        assert!(valid_smsc_type(128));
        assert!(!valid_smsc_type(127));
    }

    #[test]
    fn archive_timestamp_matches_modem_format_and_sorts() {
        // Unix 0 + UTC+8 → 1970-01-01 08:00:00，时区 +32（15 分钟单位）
        let ts = format_archive_timestamp(0, 8 * 3600);
        assert_eq!(ts, "70/01/01,08:00:00+32");
        // 归档时间戳能被同一套排序函数解析
        let sent = Sms {
            timestamp: ts.clone(),
            direction: "sent".into(),
            ..Sms::default()
        };
        let recv = Sms {
            timestamp: "70/01/01,07:59:59+32".into(),
            ..Sms::default()
        };
        let sorted = sort_newest_first(vec![recv, sent]);
        assert_eq!(sorted[0].direction, "sent");
        assert!(sorted[0].is_sent());
    }
}
