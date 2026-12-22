//! 厂商私有的「服务小区」行解析。
//!
//! 这些厂商的 `QENG` 全部返回 ERROR，服务小区只能用各自的私有指令：
//!
//! | 厂商 | 指令 | 形态 |
//! | --- | --- | --- |
//! | 高新兴 | `AT+ZCELLINFO?` | `+ZCELLINFO:<技术>:tac:…` 或 `+ZCELLINFO: <TAC>,cellid:…` |
//! | 美格 | `AT^CELLINFO=<cid>` | CSV（5G / LTE-NR 两套列序） |
//! | 有方 | `AT+NETDMSGEX` | CSV（NR / LTE / WCDMA 三套列序） |
//! | 合宙 | `AT+CCED=0,1` | `+CCED:LTE CURRENT CELL:<13 列>` |
//! | Sierra | `AT!GSTATUS?` | `键: 值` 全量转储 |
//! | Thales / 富士康 | `AT^DEBUG` | `键: 值` + `RAT:` |
//! | Telit | `AT#CAINFOEXT?` | `PCC-…` / `SCCn-…` 行内 `键:值` |
//!
//! 解析口径逐条对齐 Go 原型（`module/<vendor>/cell.go`）；解析不出的字段
//! 一律留 0/空，不猜列序 —— 宁可页面显示「未上报」，也不编一份假数据。
//! 指令本身由各厂商的 `VendorSpec::serving_cell_cmd()` 提供。

use std::collections::HashMap;

use super::cells::{band_from_earfcn, band_from_earfcn_for_plmn, normalize_tech, operator_name, CellInfo};
use crate::modem::vendor::Vendor;
use crate::modem::model::network::CcInfo;

/// 把一行里所有 `key:value` 拆出来（逗号 / 空白分隔，键小写、值去引号）。
fn kv_pairs(line: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for tok in line.split(|c: char| c == ',' || c.is_whitespace()) {
        let tok = tok.trim();
        if let Some((k, v)) = tok.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            if k.is_empty() {
                continue;
            }
            let v = v.trim().trim_matches('"').trim();
            out.insert(k, v.to_string());
        }
    }
    out
}

fn kv_int(map: &HashMap<String, String>, keys: &[&str]) -> i32 {
    for k in keys {
        if let Some(v) = map.get(*k) {
            if let Some(n) = atoi(v) {
                return n;
            }
        }
    }
    0
}

fn kv_str<'a>(map: &'a HashMap<String, String>, keys: &[&str]) -> &'a str {
    for k in keys {
        if let Some(v) = map.get(*k) {
            if !v.is_empty() {
                return v;
            }
        }
    }
    ""
}

fn atoi(s: &str) -> Option<i32> {
    let s = s.trim().trim_matches('"');
    s.parse::<i32>().ok()
}

/// 频段文本 → 数字（`B3` / `n78` / `LTE BAND 3` / `78`）。
fn band_text(s: &str) -> i32 {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or(0)
}

/// PLMN 规范化：只留数字；`460+11` 交给调用方拆。
fn plmn_digits(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_digit()).collect()
}

fn make_cell(tech: &str) -> CellInfo {
    CellInfo {
        tech: normalize_tech(tech).to_string(),
        serving: true,
        ..Default::default()
    }
}

/// 收尾：频段缺失时按频点反推；没有任何身份/频率信息则视为未上报。
fn finish(mut c: CellInfo) -> Option<CellInfo> {
    if c.band == 0 && c.earfcn > 0 {
        let plmn = format!("{}{}", c.mcc, c.mnc);
        c.band = band_from_earfcn_for_plmn(&c.tech, c.earfcn, &plmn);
    }
    if c.cell_id.is_empty() && c.pcid == 0 && c.band == 0 && c.earfcn == 0 {
        return None;
    }
    if !c.mcc.is_empty() && !c.mnc.is_empty() {
        c.operator = Some(operator_name(&c.mcc, &c.mnc));
    }
    Some(c)
}

/// 按厂商分派服务小区解析；不认识的厂商返回 `None`。
pub fn parse_serving(vendor: Vendor, resp: &str) -> Option<CellInfo> {
    match vendor {
        Vendor::Gosuncn => parse_gosuncn(resp),
        Vendor::Meig => parse_meig(resp),
        Vendor::Neoway => parse_neoway(resp),
        Vendor::Openluat => parse_openluat(resp),
        Vendor::Sierra => parse_sierra(resp),
        Vendor::Thales | Vendor::Foxconn => parse_thales(resp),
        Vendor::Telit => parse_telit(resp).0,
        _ => None,
    }
}

// ---------------------------------------------------------------- 高新兴

/// `AT+ZCELLINFO?`：高通平台带 `技术:` 前缀 + `键:值`；LTE 平台是
/// `<TAC>,cellid:<id>,pci:<n>,band:<n>`。
pub fn parse_gosuncn(resp: &str) -> Option<CellInfo> {
    for line in resp.lines() {
        let line = line.trim();
        let Some(pos) = line.to_ascii_uppercase().find("+ZCELLINFO") else {
            continue;
        };
        let rest = line[pos + "+ZCELLINFO".len()..].trim_start_matches(':').trim();
        if rest.is_empty() {
            continue;
        }
        let kv = kv_pairs(rest);
        // 高通平台：`NR5G:tac:…`
        let (tech, body) = match rest.split_once(':') {
            Some((head, body))
                if matches!(
                    head.trim().to_ascii_uppercase().as_str(),
                    "NR5G" | "NR" | "LTE" | "LAC"
                ) =>
            {
                (head.trim().to_string(), body.trim())
            }
            _ => (String::new(), rest),
        };
        if !tech.is_empty() {
            let mut c = make_cell(&tech);
            if tech.eq_ignore_ascii_case("LAC") {
                c.tech = "WCDMA".to_string();
                c.tac = kv_int(&kv, &["lac"]);
            } else {
                c.tac = kv_int(&kv, &["tac"]);
            }
            c.mcc = plmn_digits(kv_str(&kv, &["mcc"]));
            c.mnc = plmn_digits(kv_str(&kv, &["mnc"]));
            c.cell_id = kv_str(&kv, &["cell_id", "cellid"]).to_string();
            c.pcid = {
                let p = kv_int(&kv, &["pci"]);
                if p != 0 {
                    p
                } else {
                    kv_int(&kv, &["psc"])
                }
            };
            c.band = kv_int(&kv, &["band"]);
            c.earfcn = kv_int(&kv, &["freq", "earfcn"]);
            c.rsrp = kv_int(&kv, &["rsrp"]);
            c.rsrq = kv_int(&kv, &["rsrq"]);
            c.rssi = kv_int(&kv, &["rssi"]);
            c.sinr = kv_int(&kv, &["sinr"]);
            c.raw = Some(line.to_string());
            if let Some(c) = finish(c) {
                return Some(c);
            }
            continue;
        }
        // LTE 平台：首格 TAC
        let tac = rest
            .split(',')
            .next()
            .and_then(|s| atoi(s.trim()))
            .unwrap_or(0);
        let mut c = make_cell("LTE");
        c.tac = tac;
        c.cell_id = kv_str(&kv, &["cellid", "cell_id"]).to_string();
        c.pcid = kv_int(&kv, &["pci"]);
        c.band = kv_int(&kv, &["band"]);
        c.raw = Some(line.to_string());
        if let Some(c) = finish(c) {
            return Some(c);
        }
    }
    None
}

// ---------------------------------------------------------------- 美格

/// `AT^CELLINFO=<cid>` 的 CSV。
pub fn parse_meig(resp: &str) -> Option<CellInfo> {
    for line in resp.lines() {
        let up = line.to_ascii_uppercase();
        let Some(pos) = up.find("^CELLINFO:") else {
            continue;
        };
        let rest = &line[pos + "^CELLINFO:".len()..];
        let f: Vec<String> = rest
            .split(',')
            .map(|s| s.trim().trim_matches('"').to_string())
            .collect();
        if f.len() < 5 {
            continue;
        }
        let at = |i: usize| f.get(i - 1).map(String::as_str).unwrap_or("");
        let n = |i: usize| atoi(at(i)).unwrap_or(0);
        let rat = at(1).to_ascii_uppercase();
        let mut c;
        if rat == "5G" || rat.contains("NR") && !rat.contains("LTE") {
            c = make_cell("NR");
            c.state = "5G".to_string();
            c.mcc = plmn_digits(at(3));
            c.mnc = plmn_digits(at(4));
            c.cell_id = at(5).to_string();
            c.pcid = n(6);
            c.tac = n(7);
            c.band = n(8);
            c.bandwidth = n(9);
            c.rsrp = n(15);
            c.rsrq = n(16);
            let s = n(17);
            if s != 0 {
                c.sinr = s / 10;
            }
        } else if rat.replace('_', "-").contains("LTE-NR") || rat.contains("ENDC") {
            c = make_cell("LTE");
            c.state = "EN-DC".to_string();
            c.mcc = plmn_digits(at(3));
            c.mnc = plmn_digits(at(4));
            c.pcid = n(6);
            c.cell_id = at(8).to_string();
            c.tac = n(9);
            c.band = n(10);
            c.bandwidth = n(11);
            c.rsrp = n(15);
            c.rsrq = n(16);
            let s = n(17);
            if s != 0 {
                c.sinr = s / 10;
            }
        } else {
            continue;
        }
        c.raw = Some(line.trim().to_string());
        if let Some(c) = finish(c) {
            return Some(c);
        }
    }
    None
}

// ---------------------------------------------------------------- 有方

/// `AT+NETDMSGEX` 的 CSV（NR / LTE / WCDMA 列序不同）。
pub fn parse_neoway(resp: &str) -> Option<CellInfo> {
    for line in resp.lines() {
        let up = line.to_ascii_uppercase();
        let Some(pos) = up.find("+NETDMSGEX") else {
            continue;
        };
        let rest = &line[pos + "+NETDMSGEX".len()..];
        let rest = rest.trim_start_matches(':').trim();
        let f: Vec<String> = rest
            .split(',')
            .map(|s| s.trim().trim_matches('"').to_string())
            .collect();
        if f.len() < 5 {
            continue;
        }
        let at = |i: usize| f.get(i - 1).map(String::as_str).unwrap_or("");
        let n = |i: usize| atoi(at(i)).unwrap_or(0);
        let tenth = |i: usize| {
            let v = n(i);
            if v != 0 {
                v / 10
            } else {
                0
            }
        };
        let mode = at(1).to_ascii_uppercase();
        let mut c = make_cell(if mode.contains("NR") {
            "NR"
        } else if mode.contains("LTE") {
            "LTE"
        } else if mode.contains("WCDMA") || mode.contains("HSDPA") || mode.contains("HSUPA") {
            "WCDMA"
        } else {
            continue;
        });
        c.state = at(1).to_string();
        // PLMN：`460+11` 或连写
        let plmn = at(2);
        if let Some((mcc, mnc)) = plmn.split_once('+') {
            c.mcc = plmn_digits(mcc);
            c.mnc = plmn_digits(mnc);
        } else {
            let d = plmn_digits(plmn);
            if d.len() >= 5 {
                c.mcc = d[..3].to_string();
                c.mnc = d[3..].to_string();
            }
        }
        c.band = band_text(at(3));
        c.earfcn = n(4);
        if c.tech == "NR" {
            c.cell_id = at(5).to_string();
            c.pcid = n(6);
            c.rsrp = tenth(7);
            c.rsrq = tenth(8);
            c.sinr = tenth(9);
        } else if c.tech == "LTE" {
            c.tac = n(5);
            c.cell_id = at(6).to_string();
            c.pcid = n(7);
            c.rsrp = tenth(10);
            c.rsrq = tenth(11);
            c.sinr = tenth(12);
            c.rssi = tenth(13);
            c.bandwidth = n(17);
        } else {
            c.tac = n(5);
            c.cell_id = at(6).to_string();
            c.pcid = n(7);
            c.rssi = tenth(13);
        }
        c.raw = Some(line.trim().to_string());
        if let Some(c) = finish(c) {
            return Some(c);
        }
    }
    None
}

// ---------------------------------------------------------------- 合宙

/// `AT+CCED=0,1`：`+CCED:LTE CURRENT CELL:<13 列>` / GSM 8 列。
pub fn parse_openluat(resp: &str) -> Option<CellInfo> {
    for line in resp.lines() {
        let s = line.trim();
        let up = s.to_ascii_uppercase();
        if !up.starts_with("+CCED") {
            continue;
        }
        let rest = s
            .trim_start_matches(|c: char| c == '+')
            .trim_start_matches("CCED")
            .trim_start_matches(':')
            .trim();
        let up_rest = rest.to_ascii_uppercase();
        if up_rest.starts_with("LTE CURRENT CELL") {
            let tail = rest[up_rest.find("LTE CURRENT CELL").unwrap_or(0) + "LTE CURRENT CELL".len()..]
                .trim_start_matches(':')
                .trim();
            let f: Vec<&str> = tail.split(',').map(str::trim).collect();
            if f.len() != 13 {
                continue;
            }
            let mut c = make_cell("LTE");
            c.state = "LTE".to_string();
            c.mcc = plmn_digits(f[0]);
            c.mnc = plmn_digits(f[1]);
            c.band = band_text(f[4]);
            // 带宽列是 PRB 数：6/15/25/50/75/100 → 1.4/3/5/10/15/20 MHz（取整）
            c.bandwidth = match f[5].trim() {
                "6" => 1,
                "15" => 3,
                "25" => 5,
                "50" => 10,
                "75" => 15,
                "100" => 20,
                _ => 0,
            };
            c.earfcn = atoi(f[6]).unwrap_or(0);
            c.cell_id = f[7].to_ascii_uppercase();
            c.rsrp = lte_rsrp(f[8]);
            c.rsrq = lte_rsrq(f[9]);
            c.tac = atoi(f[10]).unwrap_or(0);
            c.pcid = atoi(f[12]).unwrap_or(0);
            c.raw = Some(s.to_string());
            if let Some(c) = finish(c) {
                return Some(c);
            }
        } else if up_rest.starts_with("GSM CURRENT CELL INFO") {
            let tail = rest
                [up_rest.find("GSM CURRENT CELL INFO").unwrap_or(0) + "GSM CURRENT CELL INFO".len()..]
                .trim_start_matches(':')
                .trim();
            let f: Vec<&str> = tail.split(',').map(str::trim).collect();
            if f.len() != 8 {
                continue;
            }
            let mut c = make_cell("GSM");
            c.state = "GSM".to_string();
            c.mcc = plmn_digits(f[0]);
            c.mnc = plmn_digits(f[1]);
            c.tac = atoi(f[2]).unwrap_or(0);
            c.cell_id = f[3].to_ascii_uppercase();
            c.earfcn = atoi(f[7]).unwrap_or(0);
            c.raw = Some(s.to_string());
            if let Some(c) = finish(c) {
                return Some(c);
            }
        }
    }
    None
}

/// 合宙的 RSRP 原始值：负数直接用；0..97 按 `raw-141` 换算。
fn lte_rsrp(raw: &str) -> i32 {
    match atoi(raw) {
        Some(n) if (-141..=-44).contains(&n) => n,
        Some(n) if (0..=97).contains(&n) => n - 141,
        _ => 0,
    }
}

/// 合宙的 RSRQ 原始值：负数直接用；0..34 按 `raw*0.5-20` 四舍五入。
fn lte_rsrq(raw: &str) -> i32 {
    match atoi(raw) {
        Some(n) if (-20..=-3).contains(&n) => n,
        Some(n) if (0..=34).contains(&n) => ((n as f64) * 0.5 - 20.0).round() as i32,
        _ => 0,
    }
}

// ---------------------------------------------------------------- Sierra

/// `AT!GSTATUS?`：`键: 值` 全量转储；以 `System mode` / `!GSTATUS` 认领。
pub fn parse_sierra(resp: &str) -> Option<CellInfo> {
    let up_all = resp.to_ascii_uppercase();
    let kv = kv_pairs(resp);
    if !up_all.contains("!GSTATUS") && kv_str(&kv, &["system mode"]).is_empty() {
        return None;
    }
    let mode = kv_str(&kv, &["system mode", "mode"]).to_ascii_uppercase();
    let tech = if mode.contains("NR") { "NR" } else { "LTE" };
    let mut c = make_cell(tech);
    c.state = kv_str(&kv, &["system mode", "mode"]).to_string();
    for key in kv.keys() {
        let n = kv
            .get(key)
            .and_then(|v| v.split_whitespace().next())
            .and_then(atoi)
            .unwrap_or(0);
        if n == 0 {
            continue;
        }
        if key.contains("rsrp") && c.rsrp == 0 {
            c.rsrp = n;
        } else if key.contains("rsrq") && c.rsrq == 0 {
            c.rsrq = n;
        } else if key.contains("rssi") && c.rssi == 0 {
            c.rssi = n;
        } else if (key.contains("sinr") || key.contains("snr")) && c.sinr == 0 {
            c.sinr = n;
        }
    }
    let band_text = kv_str(
        &kv,
        &["nr5g band", "lte band", "active band", "band"],
    );
    if !band_text.is_empty() {
        c.band = band_text_num(band_text);
        if band_text.to_ascii_lowercase().starts_with('n') || band_text.to_ascii_uppercase().contains("NR") {
            c.tech = "NR".to_string();
        }
    }
    c.bandwidth = kv_int(&kv, &["nr5g bw", "lte bw", "bw"]);
    c.earfcn = kv_int(
        &kv,
        &["nr5g rx chan", "lte rx chan", "lte rx ch", "rx chan"],
    );
    c.pcid = kv_int(&kv, &["nr5g pci", "lte pci", "pci"]);
    c.tac = kv_int(&kv, &["nr5g tac", "lte tac", "tac"]);
    c.mcc = plmn_digits(kv_str(&kv, &["mcc"]));
    c.mnc = plmn_digits(kv_str(&kv, &["mnc"]));
    c.raw = Some(resp.lines().collect::<Vec<_>>().join("|"));
    finish(c)
}

fn band_text_num(s: &str) -> i32 {
    let s = s.trim();
    // `B3` / `n78` / `LTE BAND 3`
    band_text(s)
}

// ---------------------------------------------------------------- Thales / 富士康

/// `AT^DEBUG`：`RAT:` 决定制式，其余键带制式前缀（`lte_rsrp` / `nr_rsrp`）。
pub fn parse_thales(resp: &str) -> Option<CellInfo> {
    let kv = kv_pairs(resp);
    let rat = kv_str(&kv, &["rat"]).to_ascii_uppercase();
    if rat.is_empty() {
        return None;
    }
    let tech = if rat.contains("NR") {
        "NR"
    } else if rat.contains("LTE") {
        "LTE"
    } else if rat.contains("WCDMA") {
        "WCDMA"
    } else {
        return None;
    };
    let mut c = make_cell(tech);
    c.state = rat.clone();
    let avg = |keys: &[&str]| kv_int(&kv, keys);
    if tech == "NR" {
        c.cell_id = kv_str(&kv, &["nr_cell_id", "cell_id"]).to_string();
        c.earfcn = kv_int(&kv, &["channel", "nr_channel"]);
        c.pcid = kv_int(&kv, &["pci"]);
        c.band = kv_int(&kv, &["nr_band", "band"]);
        c.bandwidth = kv_int(&kv, &["nr_band_width", "band_width"]);
        c.sinr = avg(&["nr_snr", "snr"]);
        c.rsrp = avg(&["rsrp", "nr_rsrp"]);
        c.rsrq = avg(&["rsrq", "nr_rsrq"]);
        c.rssi = avg(&["rssi", "nr_rssi"]);
        c.tac = kv_int(&kv, &["nr_tac", "tac"]);
    } else if tech == "LTE" {
        c.cell_id = kv_str(&kv, &["lte_cell_id", "cell_id"]).to_string();
        c.earfcn = kv_int(&kv, &["channel", "lte_channel"]);
        c.pcid = kv_int(&kv, &["pci"]);
        c.band = kv_int(&kv, &["lte_band", "band"]);
        c.bandwidth = kv_int(&kv, &["lte_band_width", "band_width"]);
        c.sinr = avg(&["lte_snr", "snr"]);
        c.rsrp = avg(&["lte_rsrp", "rsrp"]);
        c.rsrq = avg(&["rsrq", "lte_rsrq"]);
        c.rssi = avg(&["lte_rssi", "rssi"]);
        c.tac = kv_int(&kv, &["lte_tac", "tac"]);
    } else {
        c.cell_id = kv_str(&kv, &["cell_id"]).to_string();
        c.earfcn = kv_int(&kv, &["channel"]);
        c.band = kv_int(&kv, &["band"]);
        c.rssi = kv_int(&kv, &["rssi"]);
        c.tac = kv_int(&kv, &["lac"]);
    }
    c.mcc = plmn_digits(kv_str(&kv, &["mcc"]));
    c.mnc = plmn_digits(kv_str(&kv, &["mnc"]));
    c.raw = Some(resp.lines().collect::<Vec<_>>().join("|"));
    finish(c)
}

// ---------------------------------------------------------------- Telit

/// Telit `AT#CAINFOEXT?` 的一行解析结果。
pub struct TelitCc {
    pub serving: Option<CellInfo>,
    pub ccs: Vec<CcInfo>,
}

/// 解析 Telit 的 `#CAINFOEXT:` + `PCC-…` / `SCCn-…` 行。
pub fn parse_telit(resp: &str) -> (Option<CellInfo>, Vec<CcInfo>) {
    let mut rat = String::new();
    let mut serving = None;
    let mut ccs = Vec::new();
    for line in resp.lines() {
        let s = line.trim();
        let up = s.to_ascii_uppercase();
        if up.starts_with("#CAINFOEXT") {
            let head = s.split_once(':').map(|(_, v)| v).unwrap_or("");
            let parts: Vec<&str> = head.split(',').map(str::trim).collect();
            if let Some(r) = parts.get(1) {
                rat = r.to_ascii_uppercase();
            }
            continue;
        }
        if !(up.contains("PCC-") || up.contains("SCC")) {
            continue;
        }
        let kv = kv_pairs(s);
        let tech = if rat.contains("NR") { "NR" } else { "LTE" };
        let band = kv_int(&kv, &["bandclass", "band"]);
        let earfcn = kv_int(&kv, &["ch", "rx_ch", "tx_ch"]);
        let pci = kv_int(&kv, &["pci"]);
        let cc = CcInfo {
            role: if up.contains("PCC-") {
                "PCC".to_string()
            } else {
                "SCC".to_string()
            },
            band,
            band_label: if tech == "NR" {
                format!("n{band}")
            } else {
                format!("B{band}")
            },
            bandwidth: 0,
            earfcn,
        };
        if up.contains("PCC-") && serving.is_none() {
            let mut c = make_cell(tech);
            c.band = band;
            c.earfcn = earfcn;
            c.pcid = pci;
            c.rsrp = kv_int(&kv, &["rsrp"]);
            c.rsrq = kv_int(&kv, &["rsrq"]);
            c.rssi = kv_int(&kv, &["rssi"]);
            let raw_sinr = kv_int(&kv, &["sinr"]);
            if raw_sinr != 0 {
                // 脚本口径：dB = -20 + raw*0.2
                c.sinr = (-20.0 + raw_sinr as f64 * 0.2) as i32;
            }
            c.tac = kv_int(&kv, &["tac"]);
            c.raw = Some(s.to_string());
            serving = finish(c);
        }
        ccs.push(cc);
    }
    (serving, ccs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gosuncn_qualcomm_and_lte_forms() {
        let q = "+ZCELLINFO:NR5G:tac:12345,cell_id:0x1A2B,pci:321,band:78,freq:627264,rsrp:-95,rsrq:-11,sinr:12,mcc:460,mnc:11\r\nOK";
        let c = parse_gosuncn(q).expect("高通形态");
        assert_eq!(c.tech, "NR");
        assert_eq!(c.pcid, 321);
        assert_eq!(c.band, 78);
        assert_eq!(c.earfcn, 627264);
        assert_eq!(c.mcc, "460");

        let lte = "+ZCELLINFO: 12345,cellid:1A2B,pci:120,band:3\r\nOK";
        let c = parse_gosuncn(lte).expect("LTE 形态");
        assert_eq!(c.tech, "LTE");
        assert_eq!(c.tac, 12345);
        assert_eq!(c.pcid, 120);
        assert_eq!(c.band, 3);
    }

    #[test]
    fn meig_5g_and_endc() {
        let g = "^CELLINFO:5G,TDD,460,11,0x1A2B,321,12345,78,100,30,0,0,0,0,-95,-11,125\r\nOK";
        let c = parse_meig(g).expect("5G");
        assert_eq!(c.tech, "NR");
        assert_eq!(c.pcid, 321);
        assert_eq!(c.tac, 12345);
        assert_eq!(c.sinr, 12);

        let e = "^CELLINFO:LTE-NR,FDD,460,11,0,120,0,1A2B,12345,3,20,0,0,0,-95,-11,80\r\nOK";
        let c = parse_meig(e).expect("EN-DC");
        assert_eq!(c.tech, "LTE");
        assert_eq!(c.state, "EN-DC");
        assert_eq!(c.pcid, 120);
        assert_eq!(c.band, 3);
    }

    #[test]
    fn neoway_lte_and_nr() {
        let l = "+NETDMSGEX:\"FDD LTE\",460+11,3,1650,12345,1A2B,120,-70,-20,-950,-110,-40,-800,20\r\nOK";
        let c = parse_neoway(l).expect("LTE");
        assert_eq!(c.tech, "LTE");
        assert_eq!(c.mcc, "460");
        assert_eq!(c.mnc, "11");
        assert_eq!(c.tac, 12345);
        assert_eq!(c.pcid, 120);
        assert_eq!(c.rsrp, -95);

        let n = "+NETDMSGEX:\"NR to 5GCN\",460+11,n78,627264,1A2B,321,-950,-110,125\r\nOK";
        let c = parse_neoway(n).expect("NR");
        assert_eq!(c.tech, "NR");
        assert_eq!(c.band, 78);
        assert_eq!(c.pcid, 321);
    }

    #[test]
    fn openluat_lte_current_cell() {
        let line = "+CCED:LTE CURRENT CELL:460,11,,,3,100,1650,1A2B,60,20,12345,,120\r\nOK";
        let c = parse_openluat(line).expect("LTE");
        assert_eq!(c.tech, "LTE");
        assert_eq!(c.band, 3);
        assert_eq!(c.earfcn, 1650);
        assert_eq!(c.rsrp, 60 - 141);
        assert_eq!(c.pcid, 120);
    }

    #[test]
    fn sierra_gstatus() {
        let resp = "!GSTATUS:\r\nSystem mode: LTE\r\nLTE band: B3\r\nLTE bw: 20\r\nLTE Rx chan: 1650\r\nLTE PCI: 120\r\nLTE RSRP: -95\r\nLTE RSRQ: -11\r\nOK";
        let c = parse_sierra(resp).expect("Sierra");
        assert_eq!(c.tech, "LTE");
        assert_eq!(c.band, 3);
        assert_eq!(c.earfcn, 1650);
        assert_eq!(c.pcid, 120);
        assert_eq!(c.rsrp, -95);
    }

    #[test]
    fn thales_debug_lte_and_nr() {
        let lte = "RAT: LTE\r\nlte_cell_id: 1A2B\r\nlte_band: 3\r\nlte_channel: 1650\r\npci: 120\r\nlte_rsrp: -95\r\nlte_rsrq: -11\r\nlte_tac: 12345\r\nOK";
        let c = parse_thales(lte).expect("Thales LTE");
        assert_eq!(c.tech, "LTE");
        assert_eq!(c.band, 3);
        assert_eq!(c.pcid, 120);

        let nr = "RAT: NR5G_SA\r\nnr_cell_id: 1A2B\r\nnr_band: 78\r\nchannel: 627264\r\npci: 321\r\nrsrp: -90\r\nnr_tac: 1\r\nOK";
        let c = parse_thales(nr).expect("Thales NR");
        assert_eq!(c.tech, "NR");
        assert_eq!(c.band, 78);
    }

    #[test]
    fn telit_cainfoext_serving_and_ccs() {
        let resp = "#CAINFOEXT: 1,NR5G\r\nPCC- BandClass:78 BW:100 CH:627264 PCI:321 RSRP:-90 RSRQ:-10 SINR:50 TAC:1\r\nSCC0- BandClass:78 BW:100 CH:627264 PCI:322\r\nOK";
        let (serving, ccs) = parse_telit(resp);
        let c = serving.expect("主载波");
        assert_eq!(c.tech, "NR");
        assert_eq!(c.band, 78);
        assert_eq!(c.pcid, 321);
        assert_eq!(c.sinr, -10); // -20 + 50*0.2
        assert_eq!(ccs.len(), 2);
        assert_eq!(ccs[1].role, "SCC");
    }
}
