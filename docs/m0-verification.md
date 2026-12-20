# M0 交付与验证记录

> 里程碑：M0 工程底座与脚手架（§10）
> 完成时间：2026-12-20｜二进制版本：`wind-chalk 0.0.1`｜schema：v1

## 交付物清单

| 计划条目 | 落地位置 | 状态 |
|---|---|---|
| workspace（7 个 crate） | `Cargo.toml` + `crates/wc-{core,channel,store,llm,tools,agent,server}` | ✅ |
| 工具链 pin / 精确锁版本 / sqlite debug 覆盖 | `rust-toolchain.toml`、`Cargo.toml`（`[profile.dev.package.libsqlite3-sys] debug=false`） | ✅ |
| 子命令分发 | `src/cli.rs`（`serve`/`doctor`/`version`/`migrate status`/`token new|revoke|list`；`gc`/`export`/`import` 明确报「未实现 + 里程碑」退出码 2） | ✅ |
| 配置：`config.json` 引导项 + 优先级 + 历史键告警 | `crates/wc-core/src/config.rs`（CLI > env > config > default、`LEGACY_RUNTIME_KEYS`） | ✅ |
| `wc-core`：信封/枚举/ID/错误码/时钟/脱敏 | `channel.rs`、`error.rs`、`ids.rs`、`clock.rs`、`redact.rs` | ✅ |
| `wc-channel`：单写线程取号 + 广播 + 游标/幂等骨架 | `writer.rs`（批量 ≤64、落库成功后才广播、`cap_payload`）、`bus.rs`、`store.rs`（`ChannelStore` trait） | ✅ |
| `wc-store`：SQLite/WAL/迁移/密钥/锁/ChannelStore 实现 | `db.rs`、`migrations.rs` + `migrations/0001_init.sql`（26 表 + 全部索引）、`secret.rs`、`lock.rs`、`store_channel.rs` | ✅ |
| `wc-server`：Axum + 中间件链 + 错误信封 + health/version + SSE 壳 + 静态托管 | `app.rs`（request_id → body_limit → host_allowlist → 安全响应头）、`error.rs`、`routes.rs`、`state.rs` | ✅ |
| 日志（脱敏 + 落文件） | `src/logging.rs`（stderr + `logs/wind-chalk.log`，写入前 `scrub_secrets`） | ✅ |
| 架构边界测试 | `tests/architecture.rs`（10 项：依赖方向、无 wasm/TUI、前端零构建与 import 规则） | ✅ |
| 脚本 | `scripts/{dev,verify,backup,smoke,check-license}.ps1` | ✅ |
| 零构建占位页 | `web/{index.html,js/main.js,css/app.css}`（无内联脚本/样式、无 CDN） | ✅ |

## 验证路径（可复跑）

```powershell
cd E:\github\wind-chalk

# 1) 质量闸门：fmt + clippy -D warnings + test + 架构测试 + web 检查
./scripts/verify.ps1 -Quick

# 2) release 单二进制（2.4 MiB）
cargo build --release

# 3) 冒烟：临时 home + 随机端口，真实二进制走完 M0 交付面
./scripts/smoke.ps1

# 4) 备份 / 许可检查
./scripts/backup.ps1
./scripts/check-license.ps1
```

### 实测结果（2026-12-20）

- `cargo fmt --all -- --check` / `cargo clippy --workspace --all-targets -- -D warnings`：通过
- `cargo test --workspace`：**104 项通过**（wc-core 30、wc-store 25、wind-chalk 17、wc-server 单测 3 + HTTP 集成 11、wc-channel 8、architecture 10）
- `cargo build --release`：`target/release/wind-chalk.exe`，2.4 MiB
- `scripts/smoke.ps1`（release 二进制）：**全部 PASS** ——
  `server ready` / `health status ok` / `health db ok (v1)` / `health loopback` / `secret key generated` /
  `version endpoint` / `static index served` / `bad Host rejected (403)` / `unknown api 404` /
  `second instance refused (E_LOCKED)` / `doctor runs` / `log file written`
- `node --check web/js/main.js`：通过
- `scripts/backup.ps1`：`E:\github\wind-chalk-backups\wind-chalk-2026-12-20-1017.zip`（183.7 KiB）

### 手工核对过的接口行为

| 行为 | 结果 |
|---|---|
| `GET /api/health` | 200；含 version/uptime/server（bind、loopback、auth_mode、port_source）/db（schema_version + ok）/key.present/home.writable/channel.subscribers |
| `GET /api/version` | 200；`{name, version, schema_version, api}` |
| `GET /api/nope` | 404 `E_NOT_FOUND` JSON 信封 |
| `Host: evil.example.com` | 403 `E_HOST`（白名单来自「回环名 + 显式 `allowed_hosts`」，`0.0.0.0` 绑定不自动放开） |
| `GET /` `GET /js/main.js` | 200；`Cache-Control: no-cache`；CSP `default-src 'self'` 等安全头齐全 |
| `GET /../Cargo.toml`、`/js/../../Cargo.toml` | 404（`safe_join` 拒绝 `..`/绝对路径/反斜杠） |
| `GET /api/sessions/{id}/events` | `text/event-stream`；先回放 `id=1,2`，新消息实时补到 `id=3`；`Last-Event-ID: 2` 只补 `seq>2`；`?after=abc` → 400 `E_VALIDATION`；未知会话 → 404 |
| 第二个 `serve` 同 home | 非零退出，错误码 `E_LOCKED` |
| `wind-chalk doctor` | 8 项 PASS/WARN 报告，`FAIL` 才非零 |
| `wind-chalk token new/list/revoke` | 64 位 hex 写 `keys/api-token`（0600）；`list` 不回显明文 |

## 与计划的偏差（记录在案，均已在代码注释说明）

1. **日志滚动**：M0 用单文件追加 + 写入前脱敏（`src/logging.rs`），每日滚动与 7 天/20 MiB 保留留到 M6；已去掉 `tracing-appender` 依赖（M6 需要时再加）。
2. **token 子命令提前实现**：`token new/revoke/list` 原计划属 M1 的鉴权，因成本极低（+40 行）已在 M0 落地；**HTTP 侧的 Bearer 校验仍在 M1**（与登录/CSRF 一并做）。
3. **空 crates 无依赖**：`wc-llm` / `wc-tools` / `wc-agent` 目前只有 `MILESTONE` 常量占位且不声明依赖；本工具链的 `cargo::unused_dependencies` 警告会让「声明了但没用」的依赖直接污染 `-D warnings`，因此这些依赖在各自里程碑用到时再加（架构测试已把禁止方向固化，加依赖时不会越界）。
4. **Windows 文件锁**：`InstanceLock` 使用 `std::fs::File::try_lock`（进程退出自动释放）；Windows 上是强制锁，持有期间其他进程连读锁文件都读不到 —— 因此 pid 只作为诊断信息，不参与锁语义。
5. **`migrate status` 不应用迁移**：只报告版本；`serve` 与 `doctor` 负责应用（doctor 需要重放到最新才能给出可信诊断）。

## 下一步（M1 起点）

M1 垂直切片（乐观 8d / 现实 10d）：`wc-llm` 的 OpenAI 兼容协议 + 本地 profile 路径、`wc-tools` 内置工具与子进程回收、`ExecutionManager` 最小版 + `RunManager::step()` 骨架、会话 CRUD + 发消息 + SSE 瞬时帧、来源守卫的 Origin/CSRF 两道、前端工作台与数据通道面板最小版。

编码前按纪律先出 M1 任务清单并确认；开始前先跑 `scripts/backup.ps1`。
