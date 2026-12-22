//! 频段编码解码：`+GTCCINFO` 的频段 / 带宽编码、ARFCN 反推，以及可读标签。
//!
//! ## 为什么需要它
//!
//! `+GTCCINFO` 服务小区的第 9、10 个字段是**编码值而不是人可读名**。
//! 原样透出时界面只会显示「频段 5041 / 带宽档位 500」，看似有值、实则不可读。
//!
//! 规则来自实机佐证 + 《Fibocom FM350 AT Commands》p126 / p133 / p191。
//! 解不出来时**返回 `None` 由调用方保留原始码**，绝不猜测。

/// 由 NR-ARFCN 反推频段号（3GPP TS 38.104 表 5.4.2.1-1 的全局频率栅格 +
/// TS 38.101-1 表 5.4.2.1-1 的各频段频率范围）。
///
/// FM350 在 NR 制式下 `+GTCCINFO` 的 `<band>` 字段实测为空，只能靠 ARFCN 反推。
/// 返回 `None` 表示落在本地表未覆盖的范围 —— 不做猜测，宁可显示空。
///
/// `operator` 为 MCC+MNC 数字码（如 `46011`）。仅用于给 3300–3800 MHz 的
/// n77/n78 重叠区提供运营商频谱佐证（对照 luci-app-fm350）：
/// - 3300–3400 MHz：电信 / 联通 / 广电共用 n77（室内）；
/// - 3400–3600 MHz：电信 3400–3500、联通 3500–3600，均为 n78；
/// - 3600–3800 MHz：国内四大运营商无公开许可，保持重叠提示；
/// - 3800–4200 MHz：仅 n77 覆盖，直接返回 n77。
///
/// 其它运营商或空值仍按「重叠不猜」返回 `n77/n78`。
///
/// ## 与 `cells::band_from_earfcn` 的关系（别当成重复实现删掉）
///
/// 两份**都保留**，职责不同：
///
/// | | 本函数 | `cells::band_from_earfcn` |
/// | --- | --- | --- |
/// | 返回 | `Option<&'static str>`（`"n77/n78"`） | `i32`（`78`） |
/// | 用途 | 给人看的标签，重叠频段显式标出 | 填 `CellInfo.band`、喂给锁频段与 `band_label` |
/// | 换算 | MHz 浮点区间 | ARFCN 整数区间直判 |
///
/// `cells::band_from_earfcn_for_plmn` 在重叠区调用 [`operator_nr_band_evidence`]
/// 落成 77 / 78；本函数同时有完整单测。
pub fn nr_band_from_arfcn(arfcn: i64, operator: &str) -> Option<&'static str> {
    let mhz = nr_arfcn_mhz(arfcn)?;
    Some(match mhz {
        _ if (2110.0..=2170.0).contains(&mhz) => "n1",
        _ if (1805.0..=1880.0).contains(&mhz) => "n3",
        _ if (869.0..=894.0).contains(&mhz) => "n5",
        _ if (925.0..=960.0).contains(&mhz) => "n8",
        // n20（791-821）与 n28（758-803）在 791-803 MHz 重叠，同样标注而不猜。
        _ if (791.0..=803.0).contains(&mhz) => "n20/n28",
        _ if (791.0..=821.0).contains(&mhz) => "n20",
        _ if (758.0..=803.0).contains(&mhz) => "n28",
        _ if (2010.0..=2025.0).contains(&mhz) => "n34",
        // n38 的下行频段（2570-2620 MHz）整体落在 n41（2496-2690 MHz）内，
        // 仅凭 ARFCN 无法区分，此处显式标注重叠而不是二选一。
        _ if (2570.0..=2620.0).contains(&mhz) => "n38/n41",
        _ if (1880.0..=1920.0).contains(&mhz) => "n39",
        _ if (2300.0..=2400.0).contains(&mhz) => "n40",
        _ if (2496.0..=2690.0).contains(&mhz) => "n41",
        // n77（3300-4200）与 n78（3300-3800）在 3300-3800 MHz 重叠：
        // 国内运营商由 MCC+MNC 频谱佐证消歧；其余保持重叠提示不猜。
        _ if (3300.0..=3800.0).contains(&mhz) => {
            operator_nr_band_evidence(operator, mhz).unwrap_or("n77/n78")
        }
        _ if (3800.0..=4200.0).contains(&mhz) => "n77",
        _ if (4400.0..=5000.0).contains(&mhz) => "n79",
        _ => return None,
    })
}

/// NR-ARFCN → 中心频率（MHz）；仅覆盖 FR1（0..=2_016_666）。
///
/// FR1 栅格：0 - 3000 MHz 用 5 kHz 步长；3000 - 24250 MHz 用 15 kHz 步长。
pub fn nr_arfcn_mhz(arfcn: i64) -> Option<f64> {
    if (0..=599_999).contains(&arfcn) {
        Some(arfcn as f64 * 0.005)
    } else if (600_000..=2_016_666).contains(&arfcn) {
        Some(3000.0 + (arfcn as f64 - 600_000.0) * 0.015)
    } else {
        None
    }
}

/// 依据国内频谱分配，给出 MCC+MNC 在该频点可佐证的 NR 频段号。
///
/// 仅在工信部许可区间内返回 `Some("n77" | "n78")`；区间外或运营商不匹配
/// 返回 `None`，由调用方保留 `n77/n78` 重叠提示，不做跨运营商猜测。
pub fn operator_nr_band_evidence(operator: &str, mhz: f64) -> Option<&'static str> {
    use super::carrier::Carrier;
    match super::carrier::carrier_from_plmn(operator)? {
        Carrier::Cect | Carrier::Cucc => {
            if (3300.0..3400.0).contains(&mhz) {
                Some("n77")
            } else if (3400.0..=3600.0).contains(&mhz) {
                Some("n78")
            } else {
                None
            }
        }
        Carrier::Cbnet => {
            if (3300.0..3400.0).contains(&mhz) {
                Some("n77")
            } else {
                None
            }
        }
        Carrier::Cmcc => None,
    }
}

/// 由 E-UTRA EARFCN 反推频段号（3GPP TS 36.101 表 5.7.3-1 的取值区间）。
///
/// 直接按区间判定，不引入浮点换算，也就不会出现边界误差。
///
/// 与 [`nr_band_from_arfcn`] 同理：返回字符串标签，`cells::band_from_earfcn`
/// 返回整数号，两者并存、各司其职（详见上一个函数的对照表）。
pub fn lte_band_from_earfcn(earfcn: i64) -> Option<&'static str> {
    Some(match earfcn {
        0..=599 => "B1",
        1200..=1949 => "B3",
        2400..=2649 => "B5",
        3450..=3799 => "B8",
        36200..=36349 => "B34",
        37750..=38249 => "B38",
        38250..=38649 => "B39",
        38650..=39649 => "B40",
        39650..=41589 => "B41",
        _ => return None,
    })
}

/// 判定 NR 频段号是否为 3GPP 已分配编号。
///
/// `<band>` 的编码解出候选频段号后，必须先过这一关：
/// 否则 `5006` 会被解成根本不存在的 `n6`。
/// 未分配编号的依据是 3GPP TS 38.101-1 / 38.101-2，
/// 与实机佐证一致 —— `AT+GTACT` 回显的 `101..171` 序列里
/// 106/109/110/111/115/116/121~124/127 全部缺席。
fn nr_band_no_is_valid(n: i32) -> bool {
    // FR1 低段 1..=105 中 3GPP 未分配的编号
    const UNASSIGNED: [i32; 11] = [6, 9, 10, 11, 15, 16, 21, 22, 23, 24, 27];
    if (1..=105).contains(&n) {
        return !UNASSIGNED.contains(&n);
    }
    // FR2 与后续补充频段只按已分配区间放行，不做「任意数字都算合法」的宽松处理
    (256..=269).contains(&n) || (510..=512).contains(&n) || (670..=710).contains(&n)
}

/// 由 `+GTCCINFO` 的 `<band>` 编码反解 NR 频段名。
///
/// 该字段存在**两套生成规则**：
///
/// 1. **数值加法**：`基数 + 频段号`，基数分三档 ——
///    `141` = 100 + 41 = n41、`101` = 100 + 1 = n1、`171` = 100 + 71 = n71；
///    `501` = 500 + 1 = n1；`5041` = 5000 + 41 = n41。
///    实机 NR 服务小区上报的 `5041` 即属此列。
/// 2. **十进制字符串拼接**：`50` 直接后接频段号。实机 `AT+GTACT` 候选列表里
///    出现过 `50512`，按数值加法无解（5000 + 512 = 5512 ≠ 50512），
///    而 `50` 接 `512` 恰好成立。
///
/// 两套规则在部分取值上同解（`5041` 两种解释都指向 n41），故先试数值加法、
/// 再试字符串拼接；候选频段号一律经过已分配性校验。
pub fn nr_band_from_code(code: &str) -> Option<String> {
    let c = code.trim();
    if c.is_empty() || c.len() > 6 || !c.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let v: i32 = c.parse().ok()?;

    // 规则 1：数值加法。基数从大到小试，先命中先返回。
    for base in [5000, 500, 100] {
        if v > base && nr_band_no_is_valid(v - base) {
            return Some(format!("n{}", v - base));
        }
    }

    // 规则 2：字符串拼接。前缀按长度降序，避免 `5041` 被 `50` 先行吃掉后误判。
    for prefix in ["500", "100", "50"] {
        if let Some(rest) = c.strip_prefix(prefix) {
            if rest.is_empty() {
                continue;
            }
            if let Ok(n) = rest.parse::<i32>() {
                if nr_band_no_is_valid(n) {
                    return Some(format!("n{}", n));
                }
            }
        }
    }
    None
}

/// 由 `+GTCCINFO` 的 `<band>` 编码反解 LTE 频段名。
///
/// 两套编码：
/// - **数值加法**：`100 + 频段号` —— `101` = B1 …… `171` = B71；
/// - **band 号直写** —— `1` = B1、`3` = B3、`41` = B41。
///
/// 两者都要求频段号落在 3GPP 已分配区间（LTE 为 1..=88，其中 16 未分配）。
pub fn lte_band_from_code(code: &str) -> Option<String> {
    let c = code.trim();
    if c.is_empty() || c.len() > 6 || !c.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let v: i32 = c.parse().ok()?;
    let accept = |n: i32| (1..=88).contains(&n) && n != 16;

    if v > 100 && accept(v - 100) {
        return Some(format!("B{}", v - 100));
    }
    if accept(v) {
        return Some(format!("B{}", v));
    }
    None
}

/// 把服务小区的 `<bandwidth>` 编码换算为可读带宽。
///
/// 同一套数字在两种制式下含义完全不同，必须由 `<rat>` 决定用哪张表：
/// - **NR**（手册 p191）：编码即带宽的 1/5，单位 MHz ——
///   `25` = 5 MHz、`50` = 10 MHz、`100` = 20 MHz、`250` = 50 MHz、
///   `450` = 90 MHz、**`500` = 100 MHz**、`1000` = 200 MHz、`2000` = 400 MHz。
///   实机 NR 服务小区返回 `500`，即 100 MHz。
/// - **LTE**：编码是资源块（RB）数 ——
///   `6` = 1.4 MHz、`15` = 3 MHz、`25` = 5 MHz、`50` = 10 MHz、
///   `75` = 15 MHz、`100` = 20 MHz。
///
/// 编码落在表外返回 `None`，由调用方保留原始值。
pub fn bandwidth_text(rat: &str, code: &str) -> Option<String> {
    let n: i32 = code.trim().parse().ok()?;
    match rat {
        "9" => {
            // 手册 p191 明确列出的 NR 带宽档位
            const NR_TABLE: [i32; 8] = [25, 50, 100, 250, 450, 500, 1000, 2000];
            if NR_TABLE.contains(&n) {
                Some(format!("{} MHz", n / 5))
            } else {
                None
            }
        }
        "4" => match n {
            6 => Some("1.4 MHz".to_string()),
            15 => Some("3 MHz".to_string()),
            25 => Some("5 MHz".to_string()),
            50 => Some("10 MHz".to_string()),
            75 => Some("15 MHz".to_string()),
            100 => Some("20 MHz".to_string()),
            _ => None,
        },
        _ => None,
    }
}

/// 频段可读短标签：NR 用 `n78`，LTE/WCDMA/GSM 用 `B3`。
///
/// `tech` 既接受归一化值（`nr` / `lte` / `wcdma` / `gsm`），也接受模组原样
/// 回值（`TDD NR5G` / `FDD LTE`），内部统一转大写后判定。
/// `band <= 0` 表示未知，返回空串而不是 `n0` / `B0`。
pub fn band_label(tech: &str, band: i32) -> String {
    if band <= 0 {
        return String::new();
    }
    let upper = tech.to_ascii_uppercase();
    if upper.contains("NR") || upper == "5G" {
        format!("n{band}")
    } else {
        format!("B{band}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nr_band_matches_live_arfcn() {
        // 实机服务小区 NARFCN = 504990 → 504990 × 5 kHz = 2524.95 MHz → n41
        assert_eq!(nr_band_from_arfcn(504_990, ""), Some("n41"));
    }

    #[test]
    fn nr_band_marks_overlapping_bands() {
        // 2595 MHz 同时落在 n38（2570-2620）与 n41（2496-2690）内
        assert_eq!(nr_band_from_arfcn(519_000, ""), Some("n38/n41"));
        // 3500 MHz → ARFCN 633333（3000 MHz 以上改用 15 kHz 步长）→ n77/n78
        assert_eq!(nr_band_from_arfcn(633_333, ""), Some("n77/n78"));
        // 4800 MHz → ARFCN 720000 → n79
        assert_eq!(nr_band_from_arfcn(720_000, ""), Some("n79"));
    }

    #[test]
    fn nr_band_out_of_table_returns_none() {
        assert_eq!(nr_band_from_arfcn(0, ""), None);
        assert_eq!(nr_band_from_arfcn(3_000_000, ""), None);
    }

    #[test]
    fn nr_band_code_decodes_all_three_encodings() {
        assert_eq!(nr_band_from_code("5041").as_deref(), Some("n41"));
        assert_eq!(nr_band_from_code("501").as_deref(), Some("n1"));
        assert_eq!(nr_band_from_code("141").as_deref(), Some("n41"));
        assert_eq!(nr_band_from_code("5078").as_deref(), Some("n78"));
        assert_eq!(nr_band_from_code("5079").as_deref(), Some("n79"));
        assert_eq!(nr_band_from_code("50512").as_deref(), Some("n512"));
        // 未分配编号与非法输入必须返回 None，不得猜
        assert_eq!(nr_band_from_code("5006"), None); // n6 未分配
        assert_eq!(nr_band_from_code("5027"), None); // n27 未分配
        assert_eq!(nr_band_from_code("500"), None);
        assert_eq!(nr_band_from_code(""), None);
        assert_eq!(nr_band_from_code("n41"), None);
    }

    #[test]
    fn lte_band_code_decodes_both_encodings() {
        assert_eq!(lte_band_from_code("101").as_deref(), Some("B1"));
        assert_eq!(lte_band_from_code("171").as_deref(), Some("B71"));
        assert_eq!(lte_band_from_code("3").as_deref(), Some("B3"));
        assert_eq!(lte_band_from_code("41").as_deref(), Some("B41"));
        // B16 未分配；越界与非法输入同样返回 None
        assert_eq!(lte_band_from_code("116"), None);
        assert_eq!(lte_band_from_code("16"), None);
        assert_eq!(lte_band_from_code(""), None);
        assert_eq!(lte_band_from_code("B3"), None);
    }

    #[test]
    fn bandwidth_code_maps_by_rat() {
        assert_eq!(bandwidth_text("9", "500").as_deref(), Some("100 MHz"));
        assert_eq!(bandwidth_text("9", "250").as_deref(), Some("50 MHz"));
        assert_eq!(bandwidth_text("9", "450").as_deref(), Some("90 MHz"));
        assert_eq!(bandwidth_text("9", "25").as_deref(), Some("5 MHz"));
        assert_eq!(bandwidth_text("9", "1000").as_deref(), Some("200 MHz"));
        assert_eq!(bandwidth_text("9", "2000").as_deref(), Some("400 MHz"));
        assert_eq!(bandwidth_text("4", "100").as_deref(), Some("20 MHz"));
        assert_eq!(bandwidth_text("4", "6").as_deref(), Some("1.4 MHz"));
        assert_eq!(bandwidth_text("9", "777"), None);
        assert_eq!(bandwidth_text("4", "250"), None);
        assert_eq!(bandwidth_text("2", "500"), None);
        assert_eq!(bandwidth_text("9", ""), None);
    }

    #[test]
    fn nr_overlap_is_disambiguated_by_operator_evidence() {
        // 3350 MHz（ARFCN 623333）在 3300-3400：电信/联通/广电 → n77，移动/未知 → 重叠
        let a3350 = 623_333;
        assert_eq!(nr_band_from_arfcn(a3350, "46011"), Some("n77")); // 电信
        assert_eq!(nr_band_from_arfcn(a3350, "46001"), Some("n77")); // 联通
        assert_eq!(nr_band_from_arfcn(a3350, "46015"), Some("n77")); // 广电
        assert_eq!(nr_band_from_arfcn(a3350, "46000"), Some("n77/n78")); // 移动不猜
        assert_eq!(nr_band_from_arfcn(a3350, ""), Some("n77/n78"));
        // 3500 MHz（ARFCN 633333）在 3400-3600：电信/联通 → n78；广电/移动不猜
        assert_eq!(nr_band_from_arfcn(633_333, "46011"), Some("n78"));
        assert_eq!(nr_band_from_arfcn(633_333, "46001"), Some("n78"));
        assert_eq!(nr_band_from_arfcn(633_333, "46015"), Some("n77/n78"));
        // 3700 MHz 在 3600-3800 无许可：一律重叠
        assert_eq!(nr_band_from_arfcn(646_666, "46011"), Some("n77/n78"));
        // 4000 MHz 在 3800-4200：只可能是 n77，无需运营商
        assert_eq!(nr_band_from_arfcn(666_666, "46011"), Some("n77"));
        assert_eq!(nr_band_from_arfcn(666_666, ""), Some("n77"));
        // 791-803 MHz n20/n28 重叠
        assert_eq!(nr_band_from_arfcn(159_000, ""), Some("n20/n28"));
    }

    #[test]
    fn lte_band_ranges() {
        assert_eq!(lte_band_from_earfcn(300), Some("B1"));
        assert_eq!(lte_band_from_earfcn(1650), Some("B3"));
        assert_eq!(lte_band_from_earfcn(2550), Some("B5"));
        assert_eq!(lte_band_from_earfcn(3600), Some("B8"));
        assert_eq!(lte_band_from_earfcn(36300), Some("B34"));
        assert_eq!(lte_band_from_earfcn(38000), Some("B38"));
        assert_eq!(lte_band_from_earfcn(38400), Some("B39"));
        assert_eq!(lte_band_from_earfcn(39000), Some("B40"));
        assert_eq!(lte_band_from_earfcn(40000), Some("B41"));
        assert_eq!(lte_band_from_earfcn(1000), None);
    }

    #[test]
    fn band_label_prefixes_by_tech() {
        assert_eq!(band_label("nr", 41), "n41");
        assert_eq!(band_label("NR", 78), "n78");
        // 模组原样回值同样认得出
        assert_eq!(band_label("TDD NR5G", 78), "n78");
        assert_eq!(band_label("lte", 3), "B3");
        assert_eq!(band_label("FDD LTE", 3), "B3");
        assert_eq!(band_label("wcdma", 1), "B1");
        // 未知频段给空串，不产出 n0 / B0
        assert_eq!(band_label("lte", 0), "");
        assert_eq!(band_label("nr", -1), "");
    }
}
