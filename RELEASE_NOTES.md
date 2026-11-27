# modem-pro v1.3.0 发版说明

发布日期：2026-11-28 ｜ 版本号 `1.3.0-1`（`VERSION`） ｜ 逐项细节见 [CHANGELOG.md](CHANGELOG.md) 的 `[1.3.0]` 条目

本版完成 **Rust + Tokio 全栈异步化**，并对照 QModem、ouyangzq/modem-pro、
luci-proto-modem-pro、luci-app-fm350、luci-app-mt5700、openvohive 六个上游做了第二轮全量审计修复。
HTTP 路由、`{code,msg,data}` 信封、WS 帧格式保持兼容，仅**新增**可选短信锁接口与 WS `token` 字段。

## 这版做了什么

### 1. 架构：守护进程全面 Tokio 化

- 移除 `tiny_http`、`ctrlc` 与 loopback 转发网关；统一多线程 Tokio 运行时
  （worker 1~4、阻塞池 48、栈 512 KiB、退出 `shutdown_timeout(5s)`）。
- 原生 HTTP/1.1：keep-alive、请求头/体上限、chunked、`100-continue`、读写超时；
  连接数 96 与在途 handler 48 双信号量，外加 30s 排队上限与 150s 响应预算。
- 原生同端口 WebSocket：每连接读/写 task + 有界发送队列，慢客户端只回收自己。
- 新增 `runtime::periodic`：Tokio 计时 + 阻塞池执行，非重入、panic 监督、状态跨拍保留；
  NTP / 流量采样 / 巡检 / 定时任务 / 热插拔全部迁入。
- 优雅退出：信号只置 `watch(true)`，按序停 accept、等在途、删 PID、刷台账、停拨号器，
  不再在信号处理器里直接 `process::exit`。

### 2. 安全

- ubus 鉴权不再 fail-open：HTTP 有响应但不可解析/非 2xx 一律拒绝；只对连接失败降级放行。
- 拒绝匿名全 0 会话 ID，校验会话回显与过期时间。
- 登录接口 60 秒 5 次限流；登出销毁 rpcd 会话；不再信任客户端 `X-Real-IP`。
- 新增可选短信锁（默认关闭）：`/api/sms/auth|lock|password`，读/删/发与屏端 WS 指令受控。

### 3. 拨号与数据面

- QMAP mux 下钻识别（`net/<父口>/net/<mux>`，`_N` 与 `.N`），不再把父口当数据口。
- IPv6 static 补每设备策略路由表与源地址规则，地址消失时主动撤销。
- QMI v6 DNS 解析；`wan_dns` 为空时用会话 DNS 兜底；MTU 变化可更新且不覆盖用户手改值。
- `IfStat` 按模组分槽；配额优先 sysfs 会话累计，换源时重建基线。
- QMI 帧坏长度重同步、pkt status 缺 TLV 不误判断线；MBIM 收发分片、CONNECT 60 字节头、
  NwError 偏移修正、去激活幂等。

### 4. 短信 / 厂商兼容

- CNMI 全厂商下发并开机首读；跨读取长短信重组；UTF-16/septet 分段，多段转 PDU。
- 展锐 USSD HEX、`AT+CGCONTRDP=1` 回退；本机号码三级回退（CNUM → CPBS/CPBR → EF_MSISDN）。
- 8 家厂商服务小区解析接线（高新兴/美格/有方/合宙/Sierra/Thales/富士康/Telit），
  这些机型不再因 `QENG` 报错导致频段/频点恒空；Telit CA 恢复。
- 锁小区补齐 Simcom / Fibocom / 鼎桥 / 展锐，统一 `1=频点+PCI / 2=仅频点` 语义；
  Simcom 解锁不再被拒绝。
- USB 网卡模式写入默认拒绝（仅移远/美格全档、百旺 ECM），读取只对 QCFG 方言发 AT。

### 5. netifd 与界面

- 上报脚本只对 bound/renew 注入 keep，deconfig 正常撤销旧租约；注入 0 处直接失败。
- `reqprefix=no` 不再被补成 `-P0`；新增 `renew_handler` 与 USR1 续租。
- 停止/卸载清理 netifd 拉起的 `modemd wan-client`；`status` 只认守护进程 PID。
- LuCI 协议页补 `extendprefix` / `mp_no_v6` / `reqopts`，纠正 `ip6prefix` 文案。

## 升级注意

1. 依赖已更新（移除 `tiny_http`/`ctrlc`），目标机仍无新增动态库依赖。
2. 外部请求不再接受 `X-Real-IP`；本机代理（127.0.0.1）仍免登录。
3. 登录接口开始限流（429）；登出会真正销毁 rpcd 会话。
4. 新增可选 `[sms] sms_password`（默认空 = 关闭）；启用后需先 `POST /api/sms/auth`。
5. USB 网卡模式对未取证厂商只读（此前会下发无效 QCFG）。

## 验证

`cargo check --all-targets`、`cargo clippy --all-targets -- -D warnings`、`cargo test --locked`
（876 passed / 0 failed / 0 ignored）全部通过；全部 shell `sh -n`、全部 LuCI JS `node --check` 通过。

## 已知未覆盖（需真机/手册）

Quectel legacy `AT+QCFG="band"` / `common/lte` 平台档；展锐 `SP*`、openluat `AT*BAND`、
高新兴 `AT+ZBAND` 频段读改写；cdc-wdm 协议类型校验与 MHI 编号映射；AT 队列硬超时；
URC 与 AT 锁彻底解耦；短信锁 LuCI 解锁 UI。
