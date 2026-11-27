//! QMI 线协议（QMUX over `/dev/cdc-wdm`）：分帧、TLV、WDS 数据呼叫。
//!
//! ## 口径来源
//!
//! 与 `files/third_party/quectel-cm` 的 `QCQMUX.h` / `QMIThread.c` 逐条对齐：
//! 帧头布局、TLV 编号、IP family 取值都照那份实现抄，避免「自己发明一套、
//! 到真机上全被拒」。关键编号：
//!
//! | 用途 | service | message |
//! | --- | --- | --- |
//! | CTL Sync | `0x00` | `0x0027` |
//! | CTL Get Client ID | `0x00` | `0x0022` |
//! | WDS Start Network Interface | `0x01`（IPv6 用 `0x11`） | `0x0020` |
//! | WDS Stop Network Interface | 同上 | `0x0021` |
//! | WDS Get Runtime Settings | 同上 | `0x002D` |
//!
//! ## 帧格式（全部小端）
//!
//! ```text
//! [0]      0x01                     IFType = QMUX
//! [1..3]   len = 整帧长度 - 1        （与 libqmi / quectel-CM 一致：长度从 IFType 之后算起）
//! [3]      ctl flags = 0x00
//! [4]      service
//! [5]      client id
//! [6]      qmux flags = 0x00（单条命令）
//! [7..9]   transaction id
//! [9..11]  message id
//! [11..13] payload 长度
//! [13..]   TLV 串（请求）/ 结果码 + TLV（应答）
//! ```
//!
//! ## 边界
//!
//! 本文件**不碰文件系统**（编解码 + 纯解析），设备 IO 在 [`super::native`]；
//! 所有解析都做长度检查，坏帧返回 `None` / 跳过，不 panic。

use std::net::{Ipv4Addr, Ipv6Addr};

/// QMUX 的 IFType。
pub const IF_TYPE_QMUX: u8 = 0x01;

/// 控制服务。
pub const SVC_CTL: u8 = 0x00;
/// WDS（IPv4 / 通用数据服务）。
pub const SVC_WDS: u8 = 0x01;
/// WDS IPv6（与 WDS 分开一个 client，和 quectel-CM 同口径）。
pub const SVC_WDS_IPV6: u8 = 0x11;
/// WDA（Wireless Data Admin）：QMAP 的数据格式（聚合协议）由它设置。
pub const SVC_WDA: u8 = 0x1A;

/// CTL Sync（拿回 client id 之前必须先同步）。
pub const CTL_SYNC: u16 = 0x0027;
/// CTL Get Client ID。
pub const CTL_GET_CLIENT_ID: u16 = 0x0022;
/// CTL Release Client ID（长驻进程必须释放，否则反复重拨会把 client id 用光）。
pub const CTL_RELEASE_CLIENT_ID: u16 = 0x0023;
/// WDS Start Network Interface。
pub const WDS_START_NETWORK: u16 = 0x0020;
/// `WDS Set Autoconnect`：TLV 0x01 = 1 字节（0 关 / 1 开）。
///
/// quectel-cm / fibocom-dial 的 `QmiWwanInit()` 都会先关掉它：
/// 不关的话固件可能在 CTL Sync 之后自己建一条默认承载，我们的 Start 会被拒
/// （`result=0x01, error=0x11` "call already present"）。
pub fn wds_set_autoconnect(transaction: u16, client: u8, enable: bool) -> Vec<u8> {
    let payload = tlv(0x01, &[u8::from(enable)]);
    encode(SVC_WDS, client, transaction, WDS_SET_AUTOCONNECT, &payload)
}

/// WDS Stop Network Interface。
pub const WDS_STOP_NETWORK: u16 = 0x0021;
/// WDS Get Runtime Settings。
pub const WDS_GET_RUNTIME_SETTINGS: u16 = 0x002D;
/// WDS Set Autoconnect（关掉固件的自动拨号，防它抢先建默认承载）。
pub const WDS_SET_AUTOCONNECT: u16 = 0x0026;
/// WDS Get Packet Service Status（探活）。
pub const WDS_GET_PKT_STATUS: u16 = 0x0022;

/// IP family 取值（`IpFamilyV4 = 0x04`、`IpFamilyV6 = 0x06`）。
pub const IP_FAMILY_V4: u8 = 0x04;
pub const IP_FAMILY_V6: u8 = 0x06;

/// 一帧解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub service: u8,
    pub client: u8,
    pub transaction: u16,
    pub message: u16,
    pub payload: Vec<u8>,
}

/// 组一帧 QMUX 命令。
pub fn encode(service: u8, client: u8, transaction: u16, message: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(13 + payload.len());
    out.push(IF_TYPE_QMUX);
    let len = 12 + payload.len() as u16; // 整帧长度 - 1
    out.extend_from_slice(&len.to_le_bytes());
    out.push(0x00); // QMI ctl flags（保留）
    out.push(service);
    out.push(client);
    out.push(0x00); // QMUX flags：单条命令
    out.extend_from_slice(&transaction.to_le_bytes());
    out.extend_from_slice(&message.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// 从缓冲区头部取一帧（不够一帧就返回 `None`，不改动缓冲区）。
pub fn take(buf: &mut Vec<u8>) -> Option<Message> {
    if buf.len() < 3 || buf[0] != IF_TYPE_QMUX {
        // 不是 QMUX（或半截头）：没法恢复，丢掉 1 字节让调用方继续找
        if !buf.is_empty() {
            buf.remove(0);
        }
        return None;
    }
    let len = u16::from_le_bytes([buf[1], buf[2]]) as usize;
    let total = len + 1;
    if total < 13 {
        // 长度字段明显错误（USB 短包 / 流错位）。**必须推进缓冲区**：
        // 旧实现直接 return None，坏帧永远留在队首，之后每一笔事务都
        // 读不到自己的应答（表现是 Start 超时、随后全部超时）。
        // 与 MBIM 侧一致：每次只丢 1 字节再找帧头。
        buf.drain(..1);
        return None;
    }
    if buf.len() < total {
        return None;
    }
    let service = buf[4];
    let client = buf[5];
    let transaction = u16::from_le_bytes([buf[7], buf[8]]);
    let message = u16::from_le_bytes([buf[9], buf[10]]);
    let plen = u16::from_le_bytes([buf[11], buf[12]]) as usize;
    if 13 + plen > total {
        buf.drain(..total);
        return None; // 长度自相矛盾，丢整帧
    }
    let payload = buf[13..13 + plen].to_vec();
    buf.drain(..total);
    Some(Message {
        service,
        client,
        transaction,
        message,
        payload,
    })
}

/// 组一个 TLV。
pub fn tlv(kind: u8, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(3 + value.len());
    out.push(kind);
    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    out.extend_from_slice(value);
    out
}

/// 遍历 TLV（`skip_result = true` 时跳过开头的 0x02 结果码）。
pub fn tlvs(payload: &[u8], skip_result: bool) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut first = true;
    while i + 3 <= payload.len() {
        let kind = payload[i];
        let len = u16::from_le_bytes([payload[i + 1], payload[i + 2]]) as usize;
        let start = i + 3;
        let end = start + len;
        if end > payload.len() {
            break; // 半截 TLV：丢尾巴
        }
        if !(first && skip_result && kind == 0x02) {
            out.push((kind, &payload[start..end]));
        }
        first = false;
        i = end;
    }
    out
}

/// 取一个 TLV 的值（`skip_result = true` 时跳过结果码）。
pub fn find_tlv(payload: &[u8], kind: u8, skip_result: bool) -> Option<&[u8]> {
    tlvs(payload, skip_result)
        .into_iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, v)| v)
}

/// 应答缺少/截断结果 TLV 时的返回值（QMI 里没有这个组合，作协议错误标记）。
pub const RESULT_PROTOCOL_ERROR: (u16, u16) = (0xFFFF, 0xFFFF);

/// 读结果码：`(result, error)`。
///
/// **响应类消息必须带 0x02 结果 TLV**（QMI 规范要求）。缺失说明应答被截断
/// 或帧错位 —— 必须判失败；早先「没有结果码就视为成功」会把畸形/断帧
/// 当成操作成功，例如 Start 实际没起来却返回成功（B-P2-11）。
pub fn result(payload: &[u8]) -> Result<(), (u16, u16)> {
    let Some(v) = find_tlv(payload, 0x02, false) else {
        return Err(RESULT_PROTOCOL_ERROR);
    };
    if v.len() < 4 {
        return Err(RESULT_PROTOCOL_ERROR);
    }
    let r = u16::from_le_bytes([v[0], v[1]]);
    let e = u16::from_le_bytes([v[2], v[3]]);
    if r == 0 && e == 0 {
        Ok(())
    } else {
        Err((r, e))
    }
}

// ---------------------------------------------------------------- 请求构造

/// CTL Sync（无 TLV）。
pub fn ctl_sync(transaction: u16) -> Vec<u8> {
    encode(SVC_CTL, 0, transaction, CTL_SYNC, &[])
}

/// CTL Get Client ID（TLV 0x01 = service）。
pub fn ctl_get_client_id(transaction: u16, service: u8) -> Vec<u8> {
    encode(
        SVC_CTL,
        0,
        transaction,
        CTL_GET_CLIENT_ID,
        &tlv(0x01, &[service]),
    )
}

/// CTL Release Client ID（TLV 0x01 = service、0x02 = client id）。
pub fn ctl_release_client_id(transaction: u16, service: u8, client: u8) -> Vec<u8> {
    let mut payload = tlv(0x01, &[service]);
    payload.extend(tlv(0x02, &[client]));
    encode(SVC_CTL, 0, transaction, CTL_RELEASE_CLIENT_ID, &payload)
}

/// WDS Start Network Interface。
///
/// TLV：`0x30` 技术偏好（1 = 3GPP）、`0x14` APN、`0x17/0x18/0x16` 认证、
/// `0x19` IP family、`0x31` profile index（`pdn > 0` 时）。
#[allow(clippy::too_many_arguments)] // QMI 请求本来就是这些 TLV，拆开反而看不出顺序
pub fn wds_start(
    transaction: u16,
    service: u8,
    client: u8,
    apn: &str,
    user: &str,
    pass: &str,
    auth: u8,
    ip_family: u8,
    pdn: i64,
) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend(tlv(0x30, &[0x01]));
    if !apn.is_empty() {
        p.extend(tlv(0x14, apn.as_bytes()));
    }
    if !user.is_empty() {
        p.extend(tlv(0x17, user.as_bytes()));
    }
    if !pass.is_empty() {
        p.extend(tlv(0x18, pass.as_bytes()));
    }
    if !user.is_empty() && !pass.is_empty() {
        p.extend(tlv(0x16, &[auth]));
    }
    p.extend(tlv(0x19, &[ip_family]));
    if pdn > 0 && pdn <= u8::MAX as i64 {
        p.extend(tlv(0x31, &[pdn as u8]));
    }
    encode(service, client, transaction, WDS_START_NETWORK, &p)
}

/// WDS Stop Network Interface（TLV 0x01 = handle）。
pub fn wds_stop(transaction: u16, service: u8, client: u8, handle: u32) -> Vec<u8> {
    encode(
        service,
        client,
        transaction,
        WDS_STOP_NETWORK,
        &tlv(0x01, &handle.to_le_bytes()),
    )
}

/// WDS Get Runtime Settings。
///
/// mask 取 quectel-CM `WdsGetRuntimeSettingReq()` 里我们用得上的四位：
/// DNS bit4 / IPv4 地址 bit8 / 网关 bit9 / MTU bit13（`0x2310`）；
/// PCSCF 两位（bit11/bit14）本项目不消费，故不发。
/// 同一 mask 对 IPv6 client 同样有效（quectel-CM 注释 "the following mask
/// also applies to IPV6"），应答里出 `0x25`/`0x26` 即 v6 地址/网关。
pub fn wds_runtime(transaction: u16, service: u8, client: u8) -> Vec<u8> {
    let mask: u32 = (1 << 4) | (1 << 8) | (1 << 9) | (1 << 13);
    encode(
        service,
        client,
        transaction,
        WDS_GET_RUNTIME_SETTINGS,
        &tlv(0x10, &mask.to_le_bytes()),
    )
}

// ---------------------------------------------------------------- QMAP（WDA）

/// WDA `Set Data Format`（QMAP 上下行聚合、链路层协议）。
pub const WDA_SET_DATA_FORMAT: u16 = 0x0020;
/// WDS `Bind Mux Data Port`（把数据呼叫绑到某个 QMAP mux）。
pub const WDS_BIND_MUX_DATA_PORT: u16 = 0x00A2;

/// 数据面端点类型，与 quectel-CM 的 `DATA_EP_TYPE_*` 同值。
pub const EP_TYPE_HSUSB: u32 = 0x02;
pub const EP_TYPE_PCIE: u32 = 0x03;

/// QMAP 版本：quectel-CM 只认 `0x05`（`0x09` 原样透传，其余归 0x05）。
pub const QMAP_VERSION: u32 = 0x05;
/// 缺省聚合窗口（驱动 `rx_urb_size`），与 quectel-CM 的 16 KiB 缺省一致。
pub const QMAP_RX_URB_SIZE: u32 = 16 * 1024;
/// USB 上数据口的 interface 编号（quectel-CM 对 MDM9x07/SDX 系列写死 0x04）。
pub const QMAP_IFACE_USB: u32 = 0x04;

/// 一组 QMAP 参数（对应 quectel-CM 的 `QMAP_SETTING`）。
///
/// 只保留真正下发给设备的字段：聚合门限那几条（0x19/0x1B/0x1C）在
/// quectel-CM 里由 `QUECTEL_UL_DATA_AGG` 控制，本项目编译时**未开**
/// （`third_party/quectel-cm/Makefile` 没有该宏），所以这里同样不发。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QmapSettings {
    /// `DATA_EP_TYPE_HSUSB` / `DATA_EP_TYPE_PCIE`。
    pub ep_type: u32,
    /// 数据口 interface 号。
    pub iface_id: u32,
    /// QMAP mux id（`0x81` = PDN 1，`0x8X` = PDN X）。
    pub mux_id: u8,
    /// 聚合协议版本。
    pub qmap_version: u32,
    /// 聚合窗口（必须与驱动的 `rx_urb_size` 一致）。
    pub rx_urb_size: u32,
}

impl QmapSettings {
    /// USB（qmi_wwan / qmi_wwan_q / qmi_wwan_f）上的 QMAP。
    pub fn usb(mux_id: u8, rx_urb_size: u32) -> Self {
        Self {
            ep_type: EP_TYPE_HSUSB,
            iface_id: QMAP_IFACE_USB,
            mux_id,
            qmap_version: QMAP_VERSION,
            rx_urb_size: if rx_urb_size == 0 {
                QMAP_RX_URB_SIZE
            } else {
                rx_urb_size
            },
        }
    }

    /// PCIe（MHI / rmnet）上的 QMAP。
    pub fn pcie(mux_id: u8, rx_urb_size: u32) -> Self {
        Self {
            ep_type: EP_TYPE_PCIE,
            ..Self::usb(mux_id, rx_urb_size)
        }
    }
}

/// WDA `Set Data Format`（TLV 顺序与 quectel-CM 的 `WdaSetDataFormat()` 一致）。
///
/// | TLV | 含义 |
/// | --- | --- |
/// | `0x10` | QOS 头：0 = no-QOS |
/// | `0x11` | 链路层协议：2 = IP |
/// | `0x12` / `0x13` | 上行 / 下行聚合协议 = QMAP 版本 |
/// | `0x15` | 下行最大报文数 = `rx_urb_size / 512` |
/// | `0x16` | 下行最大聚合尺寸 = `rx_urb_size` |
/// | `0x17` | 端点：ep_type + iface_id |
pub fn wda_set_data_format(transaction: u16, client: u8, s: &QmapSettings) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend(tlv(0x10, &[0x00]));
    p.extend(tlv(0x11, &2u32.to_le_bytes()));
    p.extend(tlv(0x12, &s.qmap_version.to_le_bytes()));
    p.extend(tlv(0x13, &s.qmap_version.to_le_bytes()));
    p.extend(tlv(0x15, &(s.rx_urb_size / 512).to_le_bytes()));
    p.extend(tlv(0x16, &s.rx_urb_size.to_le_bytes()));
    let mut ep = Vec::with_capacity(8);
    ep.extend(s.ep_type.to_le_bytes());
    ep.extend(s.iface_id.to_le_bytes());
    p.extend(tlv(0x17, &ep));
    encode(SVC_WDA, client, transaction, WDA_SET_DATA_FORMAT, &p)
}

/// 解析 `Set Data Format` 应答里的下行聚合窗口（TLV `0x16`）。
///
/// 设备会把**它实际接受的** `rx_urb_size` 回给你（与驱动里的 `rx_urb_size`
/// 必须一致）。quectel-CM 也拿这个值回填 `qmap_settings.rx_urb_size`，
/// 我们照做：回读失败就保持请求值。
pub fn parse_data_format_rx_urb(payload: &[u8]) -> Option<u32> {
    let v = find_tlv(payload, 0x16, true)?;
    if v.len() < 4 {
        return None;
    }
    Some(u32::from_le_bytes([v[0], v[1], v[2], v[3]]))
}

/// WDS `Bind Mux Data Port`：把某个 WDS client 绑到 QMAP 的 mux 上。
///
/// TLV：`0x10` 端点（ep_type + iface_id）、`0x11` mux id、`0x13` client type
/// （1 = tethered，与 quectel-CM 同值）。
pub fn wds_bind_mux(transaction: u16, service: u8, client: u8, s: &QmapSettings) -> Vec<u8> {
    let mut p = Vec::new();
    let mut ep = Vec::with_capacity(8);
    ep.extend(s.ep_type.to_le_bytes());
    ep.extend(s.iface_id.to_le_bytes());
    p.extend(tlv(0x10, &ep));
    p.extend(tlv(0x11, &[s.mux_id]));
    p.extend(tlv(0x13, &1u32.to_le_bytes()));
    encode(service, client, transaction, WDS_BIND_MUX_DATA_PORT, &p)
}

/// generic MHI（`mhi_net` / `mhi_wwan_*` 主线驱动）的 WDA `Set Data Format`：
/// **裸 IP、无聚合**。
///
/// 依据 quectel-CM `WdaSetDataFormat()` 的 `ep_type == PCIE && rx_urb_size == 0`
/// 分支（QMIThread.c:336-357）：TLV `0x10` no-QOS、`0x11` = 2（raw IP）、
/// `0x12` / `0x13` = 0（上下行都不聚合）、`0x17` 端点；**不带** 0x15/0x16 ——
/// 内核侧 `mhi_net` 只吃裸 IP 帧，固件若还按 QMAP 聚合发送，数据面对不上。
pub fn wda_set_data_format_rawip(
    transaction: u16,
    client: u8,
    ep_type: u32,
    iface_id: u32,
) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend(tlv(0x10, &[0x00]));
    p.extend(tlv(0x11, &2u32.to_le_bytes()));
    p.extend(tlv(0x12, &0u32.to_le_bytes()));
    p.extend(tlv(0x13, &0u32.to_le_bytes()));
    let mut ep = Vec::with_capacity(8);
    ep.extend(ep_type.to_le_bytes());
    ep.extend(iface_id.to_le_bytes());
    p.extend(tlv(0x17, &ep));
    encode(SVC_WDA, client, transaction, WDA_SET_DATA_FORMAT, &p)
}

/// 校验 generic MHI 的 `Set Data Format` 应答（quectel-CM QMIThread.c:843-857）。
///
/// 设备回报的链路协议必须是裸 IP（TLV `0x11` = 2），上下行聚合（`0x12`/`0x13`）
/// 必须为 0 —— 哪怕一条不满足都算失败（「generic MHI requires raw IP without
/// data aggregation」）。TLV 缺失不拦：老固件可能不回显，此时按请求值生效。
pub fn validate_data_format_rawip(payload: &[u8]) -> Result<(), String> {
    if let Some(v) = find_tlv(payload, 0x11, true) {
        if v.len() >= 4 {
            let proto = u32::from_le_bytes([v[0], v[1], v[2], v[3]]);
            if proto != 2 {
                return Err(format!(
                    "设备不接受裸 IP 数据格式（link protocol = {proto}）"
                ));
            }
        }
    }
    for t in [0x12u8, 0x13u8] {
        if let Some(v) = find_tlv(payload, t, true) {
            if v.len() >= 4 {
                let agg = u32::from_le_bytes([v[0], v[1], v[2], v[3]]);
                if agg != 0 {
                    return Err(format!(
                        "设备仍开启数据聚合（TLV {t:#04x} = {agg}）：generic MHI 只支持无聚合裸 IP"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// generic MHI 的端点绑定：与 [`wds_bind_mux`] **同一个消息号**（0x00A2），
/// 但**不带 mux id TLV**（0x11）—— 对齐上游 `WdsBindMhiEndpoint()`
/// （QMIThread.c:324-338）：TLV `0x10` 端点（ep_type + iface_id）+
/// `0x13` client type（1 = tethered）。
pub fn wds_bind_mhi(
    transaction: u16,
    service: u8,
    client: u8,
    ep_type: u32,
    iface_id: u32,
) -> Vec<u8> {
    let mut p = Vec::new();
    let mut ep = Vec::with_capacity(8);
    ep.extend(ep_type.to_le_bytes());
    ep.extend(iface_id.to_le_bytes());
    p.extend(tlv(0x10, &ep));
    p.extend(tlv(0x13, &1u32.to_le_bytes()));
    encode(service, client, transaction, WDS_BIND_MUX_DATA_PORT, &p)
}

// ---------------------------------------------------------------- 应答解析

/// Start 应答里的连接句柄（TLV 0x01，跳过结果码）。
pub fn parse_start_handle(payload: &[u8]) -> Option<u32> {
    let v = find_tlv(payload, 0x01, true)?;
    if v.len() < 4 {
        return None;
    }
    Some(u32::from_le_bytes([v[0], v[1], v[2], v[3]]))
}

/// Get Client ID 应答里的 client id（TLV 0x02，**跳过开头的同号结果码**）。
pub fn parse_client_id(payload: &[u8]) -> Option<u8> {
    let v = find_tlv(payload, 0x02, true)?;
    v.first().copied()
}

/// 数据呼叫状态：`2` = connected，`1` = disconnected。
pub fn parse_pkt_status(payload: &[u8]) -> Option<u8> {
    find_tlv(payload, 0x01, true).and_then(|v| v.first().copied())
}

/// 运行时设置（地址/网关/DNS/MTU）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeSettings {
    pub ipv4: Option<Ipv4Addr>,
    pub gateway: Option<Ipv4Addr>,
    pub subnet: Option<Ipv4Addr>,
    pub dns: Vec<Ipv4Addr>,
    /// IPv6 DNS（TLV 0x27 / 0x28）。旧实现只解析 0x15/0x16，纯 IPv6 网络的
    /// DNS 信息全部丢失。
    pub dns6: Vec<Ipv6Addr>,
    pub mtu: Option<u32>,
    pub ipv6: Option<(Ipv6Addr, u8)>,
    pub ipv6_gateway: Option<(Ipv6Addr, u8)>,
}

fn ipv4(v: &[u8]) -> Option<Ipv4Addr> {
    (v.len() >= 4).then(|| Ipv4Addr::new(v[0], v[1], v[2], v[3]))
}

fn ipv6(v: &[u8]) -> Option<(Ipv6Addr, u8)> {
    if v.len() < 16 {
        return None;
    }
    let mut a = [0u8; 16];
    a.copy_from_slice(&v[..16]);
    Some((Ipv6Addr::from(a), v.get(16).copied().unwrap_or(64)))
}

/// 解析 Get Runtime Settings 应答。
pub fn parse_runtime(payload: &[u8]) -> RuntimeSettings {
    let mut out = RuntimeSettings::default();
    for (kind, v) in tlvs(payload, true) {
        match kind {
            0x15 => out.dns.extend(ipv4(v)),
            0x16 => out.dns.extend(ipv4(v)),
            0x27 | 0x28 => {
                if let Some((ip, _)) = ipv6(v) {
                    out.dns6.push(ip);
                }
            }
            0x1E => out.ipv4 = ipv4(v),
            0x20 => out.gateway = ipv4(v),
            0x21 => out.subnet = ipv4(v),
            0x25 => out.ipv6 = ipv6(v),
            0x26 => out.ipv6_gateway = ipv6(v),
            0x29 if v.len() >= 4 => {
                out.mtu = Some(u32::from_le_bytes([v[0], v[1], v[2], v[3]]));
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctl_sync_golden_bytes() {
        // 13 字节整帧：IFType + len(=12) + 2 个 flags + service/client + tid + msg + 空 payload
        assert_eq!(
            ctl_sync(1),
            vec![0x01, 0x0C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x27, 0x00, 0x00, 0x00]
        );
    }

    #[test]
    fn encode_then_decode_roundtrip() {
        let frame = wds_start(0x1234, SVC_WDS, 7, "ctnet", "", "", 0, IP_FAMILY_V4, 0);
        let mut buf = frame.clone();
        let m = take(&mut buf).expect("完整帧");
        assert!(buf.is_empty(), "一帧正好吃完");
        assert_eq!(m.service, SVC_WDS);
        assert_eq!(m.client, 7);
        assert_eq!(m.transaction, 0x1234);
        assert_eq!(m.message, WDS_START_NETWORK);
        // APN TLV 0x14 在 payload 里
        assert_eq!(find_tlv(&m.payload, 0x14, false), Some(&b"ctnet"[..]));
        // 整帧长度字段 = 帧长 - 1
        assert_eq!(
            u16::from_le_bytes([frame[1], frame[2]]) as usize + 1,
            frame.len()
        );
    }

    #[test]
    fn set_autoconnect_carries_one_byte_tlv() {
        let mut buf = wds_set_autoconnect(3, 5, false);
        let m = take(&mut buf).expect("完整帧");
        assert_eq!(m.service, SVC_WDS);
        assert_eq!(m.client, 5);
        assert_eq!(m.message, WDS_SET_AUTOCONNECT);
        assert_eq!(find_tlv(&m.payload, 0x01, false), Some(&[0u8][..]));
        let mut buf = wds_set_autoconnect(3, 5, true);
        let m = take(&mut buf).expect("完整帧");
        assert_eq!(find_tlv(&m.payload, 0x01, false), Some(&[1u8][..]));
    }

    #[test]
    fn release_client_id_carries_service_and_client() {
        let mut buf = ctl_release_client_id(7, SVC_WDS, 3);
        let m = take(&mut buf).expect("完整帧");
        assert_eq!(m.service, SVC_CTL);
        assert_eq!(m.message, CTL_RELEASE_CLIENT_ID);
        assert_eq!(find_tlv(&m.payload, 0x01, false), Some(&[SVC_WDS][..]));
        assert_eq!(find_tlv(&m.payload, 0x02, false), Some(&[3][..]));
    }

    #[test]
    fn take_handles_partial_and_garbage() {
        let mut buf = ctl_sync(9);
        buf.truncate(6); // 半截
        assert!(take(&mut buf).is_none());
        assert_eq!(buf.len(), 6, "半截帧不能丢，等下一次 read 补齐");
        // 垃圾字节：丢 1 字节继续找
        let mut junk = vec![0xAA, 0xBB];
        assert!(take(&mut junk).is_none());
        assert_eq!(junk, vec![0xBB]);
    }

    #[test]
    fn take_recovers_from_impossible_length_instead_of_stalling() {
        // 帧长字段被读成 < 12（USB 短包 / 错位）：旧实现 return None 且不推进，
        // 坏帧永远卡在队首，之后每一笔事务都超时。现在必须丢掉 1 字节重同步，
        // 并在后续字节里重新找到合法帧。
        let good = ctl_sync(42);
        let mut buf = vec![0x01, 0x02, 0x00]; // total = 3 < 13
        buf.extend_from_slice(&good);
        // 第一次调用丢掉 1 字节并返回 None；循环调用直到拿到 good
        let mut got = None;
        for _ in 0..8 {
            if let Some(m) = take(&mut buf) {
                got = Some(m);
                break;
            }
        }
        let m = got.expect("坏长度之后必须还能读到合法帧");
        assert_eq!(m.transaction, 42);
        assert!(buf.is_empty());
    }

    #[test]
    fn take_rejects_inconsistent_length() {
        // 帧头说 payload 100 字节，实际只有 1 字节 TLV → 整帧丢弃，不 panic
        let mut frame = encode(SVC_WDS, 1, 1, WDS_START_NETWORK, &[]);
        frame[11] = 100;
        frame[12] = 0;
        let mut buf = frame;
        assert!(take(&mut buf).is_none());
        assert!(buf.is_empty());
    }

    #[test]
    fn tlv_iteration_and_result() {
        let mut p = tlv(0x02, &[0, 0, 0, 0]);
        p.extend(tlv(0x01, &[1, 2, 3]));
        assert!(result(&p).is_ok());
        // 跳过结果码后只剩 0x01
        assert_eq!(find_tlv(&p, 0x01, true), Some(&[1u8, 2, 3][..]));
        // 半截 TLV 不 panic
        assert!(tlvs(&[0x02, 0xFF, 0x00, 0x01], true).is_empty());
        // 失败结果码
        let bad = tlv(0x02, &[1, 0, 0x2D, 0]);
        assert_eq!(result(&bad), Err((1, 45)));
        // 缺结果 TLV / 结果 TLV 被截断 ⇒ 协议错误，不能当成功（B-P2-11）
        assert_eq!(result(&tlv(0x01, &[1, 2])), Err(RESULT_PROTOCOL_ERROR));
        assert_eq!(result(&tlv(0x02, &[0, 0])), Err(RESULT_PROTOCOL_ERROR));
        assert_eq!(result(&[]), Err(RESULT_PROTOCOL_ERROR));
    }

    #[test]
    fn client_id_is_not_confused_with_result_code() {
        // 应答：结果码 0x02(4B) + 服务 0x01 + client id 0x02(1B)
        let mut p = tlv(0x02, &[0, 0, 0, 0]);
        p.extend(tlv(0x01, &[SVC_WDS]));
        p.extend(tlv(0x02, &[9]));
        assert_eq!(parse_client_id(&p), Some(9));
        assert_eq!(parse_client_id(&tlv(0x02, &[0, 0, 0, 0])), None);
    }

    #[test]
    fn start_handle_parsing() {
        let mut p = tlv(0x02, &[0, 0, 0, 0]);
        p.extend(tlv(0x01, &0xDEAD_BEEFu32.to_le_bytes()));
        assert_eq!(parse_start_handle(&p), Some(0xDEAD_BEEF));
        // 句柄 TLV 太短 ⇒ None（不 panic）
        let mut short = tlv(0x02, &[0, 0, 0, 0]);
        short.extend(tlv(0x01, &[1]));
        assert_eq!(parse_start_handle(&short), None);
    }

    #[test]
    fn packet_status_parsing() {
        let mut p = tlv(0x02, &[0, 0, 0, 0]);
        p.extend(tlv(0x01, &[2, 1, 0, 0]));
        assert_eq!(parse_pkt_status(&p), Some(2));
        let mut p = tlv(0x02, &[0, 0, 0, 0]);
        p.extend(tlv(0x01, &[1, 1, 0, 0]));
        assert_eq!(parse_pkt_status(&p), Some(1));
        assert_eq!(parse_pkt_status(&[]), None);
    }

    #[test]
    fn runtime_settings_parse() {
        let mut p = tlv(0x02, &[0, 0, 0, 0]);
        p.extend(tlv(0x1E, &[10, 4, 83, 16]));
        p.extend(tlv(0x20, &[10, 4, 83, 1]));
        p.extend(tlv(0x21, &[255, 255, 255, 0]));
        p.extend(tlv(0x15, &[202, 96, 128, 86]));
        p.extend(tlv(0x16, &[202, 96, 134, 133]));
        p.extend(tlv(0x29, &1500u32.to_le_bytes()));
        let s = parse_runtime(&p);
        assert_eq!(s.ipv4, Some(Ipv4Addr::new(10, 4, 83, 16)));
        assert_eq!(s.gateway, Some(Ipv4Addr::new(10, 4, 83, 1)));
        assert_eq!(s.subnet, Some(Ipv4Addr::new(255, 255, 255, 0)));
        assert_eq!(
            s.dns,
            vec![
                Ipv4Addr::new(202, 96, 128, 86),
                Ipv4Addr::new(202, 96, 134, 133)
            ]
        );
        assert_eq!(s.mtu, Some(1500));

        // 空 payload / 只有结果码：全空，不 panic
        assert_eq!(parse_runtime(&[]), RuntimeSettings::default());
        assert_eq!(
            parse_runtime(&tlv(0x02, &[0, 0, 0, 0])),
            RuntimeSettings::default()
        );
    }

    #[test]
    fn ipv6_address_carries_prefix_length() {
        let mut addr = [0u8; 16];
        addr[0] = 0x24;
        addr[1] = 0x0e;
        let mut v = addr.to_vec();
        v.push(64);
        let mut p = tlv(0x02, &[0, 0, 0, 0]);
        p.extend(tlv(0x25, &v));
        let s = parse_runtime(&p);
        assert_eq!(s.ipv6, Some((Ipv6Addr::from(addr), 64)));
    }

    #[test]
    fn set_data_format_matches_quectel_layout() {
        let s = QmapSettings::usb(0x81, 16 * 1024);
        let mut buf = wda_set_data_format(0x10, 4, &s);
        let m = take(&mut buf).expect("完整帧");
        assert_eq!(m.service, SVC_WDA);
        assert_eq!(m.client, 4);
        assert_eq!(m.message, WDA_SET_DATA_FORMAT);
        // 链路层协议写死 IP(2)
        assert_eq!(
            find_tlv(&m.payload, 0x11, false),
            Some(&2u32.to_le_bytes()[..])
        );
        // 上下行聚合协议都是 QMAP 0x05
        assert_eq!(
            find_tlv(&m.payload, 0x12, false),
            Some(&5u32.to_le_bytes()[..])
        );
        assert_eq!(
            find_tlv(&m.payload, 0x13, false),
            Some(&5u32.to_le_bytes()[..])
        );
        // 最大报文数 = 窗口 / 512；最大尺寸 = 窗口
        assert_eq!(
            find_tlv(&m.payload, 0x15, false),
            Some(&32u32.to_le_bytes()[..])
        );
        assert_eq!(
            find_tlv(&m.payload, 0x16, false),
            Some(&(16 * 1024u32).to_le_bytes()[..])
        );
        // 端点 TLV：ep_type=HSUSB(2) + iface_id=4
        let ep = find_tlv(&m.payload, 0x17, false).expect("端点 TLV");
        assert_eq!(ep.len(), 8);
        assert_eq!(
            u32::from_le_bytes([ep[0], ep[1], ep[2], ep[3]]),
            EP_TYPE_HSUSB
        );
        assert_eq!(u32::from_le_bytes([ep[4], ep[5], ep[6], ep[7]]), 4);
        // QOS 头 = 0
        assert_eq!(find_tlv(&m.payload, 0x10, false), Some(&[0u8][..]));
    }

    #[test]
    fn set_data_format_uses_pcie_endpoint() {
        let s = QmapSettings::pcie(0x81, 32 * 1024);
        let mut buf = wda_set_data_format(1, 2, &s);
        let m = take(&mut buf).expect("完整帧");
        let ep = find_tlv(&m.payload, 0x17, false).expect("端点 TLV");
        assert_eq!(
            u32::from_le_bytes([ep[0], ep[1], ep[2], ep[3]]),
            EP_TYPE_PCIE
        );
        assert_eq!(
            find_tlv(&m.payload, 0x16, false),
            Some(&(32 * 1024u32).to_le_bytes()[..])
        );
    }

    #[test]
    fn bind_mux_carries_mux_id_and_client_type() {
        let s = QmapSettings::usb(0x83, 16 * 1024);
        let mut buf = wds_bind_mux(7, SVC_WDS_IPV6, 5, &s);
        let m = take(&mut buf).expect("完整帧");
        assert_eq!(m.service, SVC_WDS_IPV6);
        assert_eq!(m.client, 5);
        assert_eq!(m.message, WDS_BIND_MUX_DATA_PORT);
        assert_eq!(find_tlv(&m.payload, 0x11, false), Some(&[0x83u8][..]));
        assert_eq!(
            find_tlv(&m.payload, 0x13, false),
            Some(&1u32.to_le_bytes()[..])
        );
        let ep = find_tlv(&m.payload, 0x10, false).expect("端点 TLV");
        assert_eq!(ep.len(), 8);
    }

    #[test]
    fn data_format_response_returns_rx_urb_size() {
        // 应答：结果码 + TLV 0x16（窗口） + 其他无关 TLV
        let mut p = tlv(0x02, &[0, 0, 0, 0]);
        p.extend(tlv(0x16, &(32 * 1024u32).to_le_bytes()));
        p.extend(tlv(0x11, &2u32.to_le_bytes()));
        assert_eq!(parse_data_format_rx_urb(&p), Some(32 * 1024));
        // 没有 TLV / 长度不足 ⇒ None（调用方保持请求值）
        assert_eq!(parse_data_format_rx_urb(&[]), None);
        let mut short = tlv(0x02, &[0, 0, 0, 0]);
        short.extend(tlv(0x16, &[1, 2]));
        assert_eq!(parse_data_format_rx_urb(&short), None);
    }

    #[test]
    fn rawip_data_format_is_the_simplified_mhi_layout() {
        // 对齐 quectel-CM 的 generic-MHI 分支：裸 IP + 无聚合，不带 0x15/0x16
        let mut buf = wda_set_data_format_rawip(3, 7, EP_TYPE_PCIE, QMAP_IFACE_USB);
        let m = take(&mut buf).expect("完整帧");
        assert_eq!(m.service, SVC_WDA);
        assert_eq!(m.client, 7);
        assert_eq!(m.message, WDA_SET_DATA_FORMAT);
        assert_eq!(
            find_tlv(&m.payload, 0x11, false),
            Some(&2u32.to_le_bytes()[..])
        );
        assert_eq!(
            find_tlv(&m.payload, 0x12, false),
            Some(&0u32.to_le_bytes()[..])
        );
        assert_eq!(
            find_tlv(&m.payload, 0x13, false),
            Some(&0u32.to_le_bytes()[..])
        );
        assert_eq!(
            find_tlv(&m.payload, 0x15, false),
            None,
            "裸 IP 不带聚合参数"
        );
        assert_eq!(find_tlv(&m.payload, 0x16, false), None);
        let ep = find_tlv(&m.payload, 0x17, false).expect("端点 TLV");
        assert_eq!(
            u32::from_le_bytes([ep[0], ep[1], ep[2], ep[3]]),
            EP_TYPE_PCIE
        );
        assert_eq!(
            u32::from_le_bytes([ep[4], ep[5], ep[6], ep[7]]),
            QMAP_IFACE_USB
        );
        assert_eq!(find_tlv(&m.payload, 0x10, false), Some(&[0u8][..]));
    }

    #[test]
    fn rawip_data_format_validation_follows_quectel_gates() {
        let ok = |tlvs: Vec<(u8, Vec<u8>)>| {
            let mut p = tlv(0x02, &[0, 0, 0, 0]);
            for (t, v) in tlvs {
                p.extend(tlv(t, &v));
            }
            validate_data_format_rawip(&p)
        };
        // 裸 IP + 无聚合（应答回显）⇒ 通过
        assert!(ok(vec![
            (0x11, 2u32.to_le_bytes().to_vec()),
            (0x12, 0u32.to_le_bytes().to_vec()),
            (0x13, 0u32.to_le_bytes().to_vec()),
        ])
        .is_ok());
        // TLV 全缺（老固件不回显）⇒ 按请求值生效，放行
        assert!(ok(vec![]).is_ok());
        // 链路协议不是裸 IP ⇒ 拒绝（内核 mhi_net 只吃裸 IP）
        assert!(ok(vec![(0x11, 1u32.to_le_bytes().to_vec())]).is_err());
        // 仍在聚合 ⇒ 拒绝
        assert!(ok(vec![
            (0x11, 2u32.to_le_bytes().to_vec()),
            (0x12, 5u32.to_le_bytes().to_vec())
        ])
        .is_err());
        assert!(ok(vec![
            (0x11, 2u32.to_le_bytes().to_vec()),
            (0x13, 9u32.to_le_bytes().to_vec())
        ])
        .is_err());
    }

    #[test]
    fn bind_mhi_omits_the_mux_id_tlv() {
        // 与 BindMux 同一个消息号，但没有 0x11 —— 这是它存在的全部意义
        let mut buf = wds_bind_mhi(9, SVC_WDS_IPV6, 4, EP_TYPE_PCIE, QMAP_IFACE_USB);
        let m = take(&mut buf).expect("完整帧");
        assert_eq!(m.service, SVC_WDS_IPV6);
        assert_eq!(m.client, 4);
        assert_eq!(m.message, WDS_BIND_MUX_DATA_PORT);
        assert_eq!(
            find_tlv(&m.payload, 0x11, false),
            None,
            "generic MHI 不带 mux id"
        );
        assert_eq!(
            find_tlv(&m.payload, 0x13, false),
            Some(&1u32.to_le_bytes()[..])
        );
        let ep = find_tlv(&m.payload, 0x10, false).expect("端点 TLV");
        assert_eq!(
            u32::from_le_bytes([ep[0], ep[1], ep[2], ep[3]]),
            EP_TYPE_PCIE
        );
    }

    #[test]
    fn qmap_defaults_are_documented_values() {
        // 窗口 0 表示「用缺省」——不能真的下发 0（驱动会按 0 算聚合门限）
        let s = QmapSettings::usb(0x81, 0);
        assert_eq!(s.rx_urb_size, QMAP_RX_URB_SIZE);
        assert_eq!(s.qmap_version, QMAP_VERSION);
    }
}
