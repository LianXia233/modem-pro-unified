# AGENTS.md — 项目维护约定

本文件约束人工维护者与 AI 编程代理；与其它文档冲突时，以本文件为准。

## 仓库与版本

- 主仓库：<https://github.com/LianXia233/modem-pro-unified>
- 许可证：GPL-3.0-only（见根目录 `LICENSE`），修改与分发保持同一许可与作者署名。
- 版本号单一来源：根目录 `VERSION`；`Makefile`、`rust/Cargo.toml` 与之同步。
- 每次进入 `main` 的功能 / 修复 / 行为改动必须同步更新 `CHANGELOG.md`（未发布段落或新版本段落）。
- 行尾强制 LF（`.gitattributes` 已声明），禁止提交 CRLF。

## Rust / Tokio 后端健康规则

- 守护进程 `modemd` 必须是 **Rust + Tokio 全栈**：HTTP、WebSocket、周期任务、ubus 桥均跑在 Tokio 运行时。
- 异步路径（`async fn` / Tokio task / reactor）**禁止同步阻塞 IO**：不得直接 `std::fs`、`std::net`、
  `std::process::Command`、串口 AT、QMI/MBIM/sysfs 阻塞读写；统一 `tokio::task::spawn_blocking` 或
  `runtime::periodic` 托管阻塞池。
- 内嵌脚本（ucode / shell / proto）**禁止 fork 外部命令调用后端**（如 `wget`/`curl` 调 loopback HTTP）；
  LuCI 访问后端统一经 ubus 对象 `modemd.request`，由 Rust 侧调用 `http::router::handle`。
- 不得引入 `tiny_http`、`ctrlc` 或新的同步运行时；新增依赖需核对许可证并同步 `Cargo.lock`。
- 新增 / 修改 Rust 代码必须补单元测试；`cargo clippy --all-targets -- -D warnings` 必须零告警。
- ubus blob 输入属于外部不可信数据：解析需做尺寸、深度与 panic 兜底，不能拖垮守护进程。

## 时间口径规则

- 业务代码取当前时间统一走 `std::time::SystemTime` / `tokio::time::Instant`（或既有 `logging::time`
  工具函数）；禁止在业务路径散落 `chrono::Local::now()`、裸 `date` 命令或依赖本地时区。
- 面向用户展示的本地时间由前端格式化；后端日志与台账使用 UTC / 明确标注时区。
- 定时、退避、超时使用单调时钟（`Instant`），不受 NTP 校时跳变影响。

## 推送前脱敏检查规则

- 每次 `git push` 前必须检查待推送的完整差异（含未暂存、暂存、新文件、提交说明）。
- 不得提交真实凭据：GitHub PAT / API Key / 密码 / 私钥 / Cookie / Webhook / 登录口令 / 真实穿透域名。
- 不得提交真实 SIM 标识（IMEI / ICCID / IMSI）、真实手机号、历史实机网段与运营商公网 IPv6；
  示例统一使用 RFC 文档段或占位值。
- 远程 URL 不得内嵌凭据；推送时临时注入令牌后立即恢复干净 URL。
- 必须执行 `sh scripts/check-desensitize.sh`：不得新增命中；若仅剩基线已有的测试夹具命中，
  需逐条确认不是真实凭据/标识并在提交说明中记录，能顺手改用文档占位值时优先改掉。

## CI 与 Actions

- CI 只使用 Node24 原生版 actions：`actions/checkout@v7`、`actions/upload-artifact@v7`、
  `actions/download-artifact@v8`；禁止回退到 Node20 版本（`@v6` 及更早）。
- 新增或修改工作流后核对引用版本一致；构建产物不得把中间缓存 / sarif 混入发布包。

## 验证清单（提交前逐项通过）

```sh
cd rust
export PATH="$HOME/.cargo/bin:$PATH"
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked

cd ..
for f in $(find luci -name '*.js'); do node --check "$f" || exit 1; done
for f in $(find . -path ./.git -prune -o -name '*.sh' -print); do sh -n "$f" || exit 1; done
sh scripts/check-desensitize.sh
```

提交使用原子化的中文 conventional commit（`feat:` / `fix:` / `refactor:` / `docs:` / `ci:` 等）。
