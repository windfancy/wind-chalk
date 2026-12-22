# wind-chalk

> 当前版本 **0.3.2**：本地 Web 多模型任务智能体 + 授权范围内的专业安全测试工具集（46 个内置安全工具 / 攻击意图与资产锚定 / 目标驱动增量重规划）。

本地运行的 **Web 多模型任务智能体**：Rust 单体后端（REST + SSE + 零构建原生 ES Modules 前端 + SQLite），
一个可执行文件即可启动；默认监听 `127.0.0.1:8888`（回环免登录）。

- 多模型角色编排：`executor / planner / compactor / memory / judge / digest / worker`，默认本地执行、云端仅做规划与判定（`local_first` 预设），
  角色可单独换 profile 并带降级链。
- 工具域：基础工具 `read/write/edit/grep/find/ls/bash/powershell/ask_question` + 子代理与白板工具 +
  **0.3.0 专业安全测试工具集**（L0 底座 `http_fetch`/`scope_*`/`evidence_*`/`shell_*`/`task_overview`/`asset_*`；
  P1 测绘 `dns_resolve`/`cert_inspect`/`crawl`/`api_discover`/`web_fingerprint`/`cve_match`/`finding_*`；
  P2 探测 `port_scan`/`service_fingerprint`/`subdomain_enumerate`/`whois_asn`/`endpoint_probe`/`header_audit`/
  `tls_audit`/`authz_diff`/`request_replay`/`traffic_*`/`coverage_report`；
  P3 验证 `param_fuzz`/`xss_probe`/`ssrf_probe`/`upload_probe`/`secret_scan`/`session_manage`/
  `oob_listener`/`poc_runner`/`report_render`/`retest_*`）+ **CLI-tool**（`cli-tools.json`）+ **MCP stdio**（`mcp.json`，工具名 `mcp__<server>__<tool>`），
  统一风险上限、审批规则、硬拒规则、目标范围、令牌桶限速与内容寻址证据库。高危工具默认超出 `tools.allow_risk=medium`，须显式提升并审批。
- 审批门：规则（string / regex / argv 前缀）+ 会话级授权 `(tool, scope_key)` + `args_hash` 防审批后改参数 + 超时拒绝。
- 计划-验收-证据闭环：计划节点、确定性/判定式验收、内容寻址证据库、检查点恢复与运行回放；
  **0.3.1 攻击意图与资产锚定**：planner 读授权范围 / 资产与事实 / 未覆盖资产 / 既有发现，为安全节点产出 `intent`
  （假设 / 类别 / 验证方式 / 证据要求 / 严重度）与 `asset_ids`（只允许资产清单内的 id，编造即校验重写），
  计划落库带 `intent_json` / `asset_ids_json` / `scope_snapshot_json`，节点指令与计划面板展示意图与锚定资产；
  **0.3.2 目标驱动闭环**：goal 级评估（确定性优先 + judge 结合证据/未覆盖资产/gaps）+ 增量重规划
  （drop 失败节点 / modify 未完成节点 / add 新验证节点，已完成节点保留），修订历史落 `plan_revisions`，
  受 `planning.max_loops`（默认 3，0=关闭）与 `planning.goal_eval_enabled` 控制。
- 上下文管理：三管理器统一压缩阈值、digest 预消化、统一 `context.compaction.*` 事件。
- 记忆 L1–L3：会话摘要 / 日摘要 / 长期事实（候选制 + 单一归属「一条事实只住一个库」），召回注入有 token 预算；
  召回按相关度 × 时间衰减（`memory.recall_half_life_days` / `memory.recall_min_score`）打分，候选超 TTL 自动归档，
  每次注入记录到「最近召回」（`memory_recalls`）。
- 配置体验：通用设置页可导出 / 导入 / 单项恢复默认，内置配置预设（`default` / `strict_security`，只改白名单键、可预览差异）；
  `config_issues` 配置体检同时出现在诊断页、`/api/health` 与 `wind-chalk doctor`。
- 提示资源：skills / prompt-templates（全局 + 受信任的项目级）。
- 数据共享与审批工作台：任务白板下半部分为只读「数据共享（只读看板）」（事实 / 发现 / 风险 / 决策 + 证据）；
  「审批工作台」负责审核（验证状态 / POE / 重测口径），与看板分离。
- 安全：Host 白名单、来源守卫 + CSRF、密钥加密（AES-256-GCM）、日志脱敏、工具输出 nonce 边界包裹、
  项目目录信任门（`trust.json` 内容摘要）、非回环绑定或 `auth=required` 时的 Argon2id 口令登录 + 登录限速。
- 定位：本地多模型任务智能体，面向**授权范围内的安全测试**与一般本地工程任务（不做扫描器 / 利用库 / MITM / 凭据窃取），
  授权边界由 `tools.target_scope` / `tools.target_scope_mode` 在审批与安全页显式维护；详见 `docs/positioning.md`。
- 可诊断：`wind-chalk doctor` 自检、`/api/logs?tail=`、`/api/health`（含 `config_issues`）、内置诊断页。

## 0.3.x 更新摘要

| 版本 | 内容 |
| --- | --- |
| **0.3.0** | 专业安全测试工具集 L0–P3（46 个内置工具：`http_fetch`/`scope_*`/`evidence_*`/`shell_*`/`asset_*`/`dns_resolve`/`cert_inspect`/`crawl`/`port_scan`/`traffic_*`/`param_fuzz`/`poc_runner`/`retest_*` 等）；`ToolEnv` 注入层；`assets`/`asset_facts`/`traffic_records` 数据底座（迁移 0011）；`TargetScope` 扩展 URL/端口/路径/方法；6 个安全测试设置键（限速/网络超时/响应上限/证据截断/代理/被动数据源） |
| **0.3.1** | planner 攻击意图与资产锚定（迁移 0012）：`plan_context` 提供授权范围 + 按范围过滤的资产/事实 + 未覆盖资产 + 既有发现；安全节点输出 `intent`（假设/类别/验证方式/证据要求/严重度）与 `asset_ids`（只允许资产清单内 id，编造即校验重写）；节点指令、计划面板、通道事件、恢复路径全链路展示 |
| **0.3.2** | 目标驱动闭环（迁移 0013）：`goal` 级评估（确定性优先 + judge 结合证据/未覆盖资产/gaps）→ 未达成时按 `planning.max_loops`（默认 3，0=关闭）增量重规划（drop 失败节点 / modify 未完成节点 / add 新验证节点，已完成节点保留）→ 修订历史落 `plan_revisions`；`planning.goal_eval_enabled` 控制 goal judge；重规划仍受 turns/tokens/timeout 硬约束 |

验证口径：`cargo clippy --workspace --all-targets -- -D warnings` 零告警、`cargo test --workspace` 全通过、`node --check` 全通过、`cargo build --release` 成功、`scripts\smoke.ps1` 冒烟全部通过。

## 快速开始

前置：Rust（stable，见 `rust-toolchain.toml`）。前端零构建（`web/` 为原生 ES Modules）。

```powershell
cargo build --release
.\target\release\wind-chalk.exe                # 启动服务（默认 127.0.0.1:8888，回环免登录）
```

打开 <http://127.0.0.1:8888/>：在「设置」页添加并激活一个模型 profile（本地 llama.cpp / Ollama / 云端均可），
然后回到「工作台」新建会话发消息。**前端资源已编译进二进制**（`--web-dir` 仅用于开发时覆盖）。

常用子命令：

```powershell
wind-chalk serve [--host ..] [--port ..] [--addr host:port] [--home dir] [--log-level info]
wind-chalk doctor                      # 自检：目录/密钥/DB/锁/绑定地址/静态资源/项目信任
wind-chalk version
wind-chalk migrate status              # 打印 DB schema 版本
wind-chalk token new|revoke|list       # 本机 API token（Bearer 调用）
wind-chalk gc                          # 回收旧证据行 + 孤儿附件文件
wind-chalk export --session <id> [--out x.zip]
wind-chalk import --file <zip>
wind-chalk export --help / -h          # 完整用法
```

### 非回环绑定（需要登录）

```powershell
# config.json（位于主目录，默认 ~/.wind-chalk/config.json）
{ "server": { "allowed_hosts": ["192.168.1.10:8888"] } }

wind-chalk serve --addr 0.0.0.0:8888
```

首次启动会生成一次性 setup 令牌（打印到控制台并写入 `keys/setup-token.txt`）。打开网页会进入「首次设置管理员」表单，
或直接调用 `POST /api/setup {username, password, setup_token}`。之后用口令登录（Argon2id，会话 cookie 7 天，
登录失败 5 次 / 5 分钟限速）。`Authorization: Bearer <api-token>` 仍可用于脚本。

## 主目录与文件布局

默认 `~/.wind-chalk`（`--home` 或 `WIND_CHALK_HOME` 覆盖）：

| 路径 | 说明 |
| --- | --- |
| `config.json` | 启动引导项（`server.allowed_hosts`、`auth`、`web_dir`、`log_level`）；运行时配置的唯一事实源是 SQLite |
| `keys/secret.key` | 32 字节主密钥（0600，加密 API key、派生 CSRF token） |
| `keys/api-token` | 可选本机 API token（`wind-chalk token new`） |
| `keys/setup-token.txt` | 需登录模式下的一次性 setup 令牌（用后删除） |
| `trust.json` | 项目目录信任记录（目录 + 配置内容摘要 + 时间） |
| `data/wind-chalk.db` | SQLite（WAL）：sessions / messages / channel_messages / runs / plans / plan_nodes / plan_revisions / assets / asset_facts / traffic_records / evidence / memory_entries / … |
| `data/evidence/<sha256>` | 证据内容寻址存储 |
| `data/files/<sha256>` | 附件内容寻址存储 |
| `data/exports/` | 导出归档（`<session>-<ts>.zip`） |
| `logs/wind-chalk.log` | 滚动日志（写入前逐行脱敏） |
| `skills/`、`prompt-templates/` | 全局提示资源 |
| `cli-tools.json`、`mcp.json` | 全局 CLI-tool / MCP server 配置 |

项目级配置（`<cwd>/.wind-chalk/{cli-tools.json,mcp.json,skills,prompt-templates}`）**必须先在界面或 `PUT /api/trust` 信任该目录**，
且配置内容一改旧信任自动失效。`wind-chalk doctor` 会报出存在未信任配置的项目目录。

## 文档

- `docs/development-plan.md`：总体设计、里程碑与验收（M0–M8）
- `docs/positioning.md`：产品定位、授权边界与术语表（0.3.2 定稿）
- `docs/configuration.md`：设置项注册表、`config.json`、环境变量、文件位置
- `docs/api.md`：REST / SSE / 错误码
- `docs/channel-contract.md`：通道消息契约（channel × kind × payload）
- `docs/m0-verification.md` … `docs/m7-verification.md`：各里程碑交付与验证记录
- `docs/v0.2.0-verification.md`：0.2.0（拆分 / 记忆召回 / 配置体验 / 前端加固 / 定位）改动与验证记录
- `NOTICE.md`：第三方依赖与许可

## 开发与验证

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\verify.ps1 -Quick   # fmt / clippy -D warnings / 测试 / 架构 / node --check
cargo build --release
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\smoke.ps1           # 真实二进制冒烟（回环免登录 + 0.0.0.0 setup/登录）
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\check-license.ps1   # 许可隔离检查
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\backup.ps1          # 打备份 zip
```

## 架构速览

| crate | 职责 |
| --- | --- |
| `wc-core` | 基础类型、错误码/信封、设置注册表、角色/模型 profile、通道消息契约、脱敏、配置解析 |
| `wc-store` | SQLite 访问（会话/消息/通道/运行/计划/证据/记忆/附件/账户/评审）、内容寻址文件、单实例锁、迁移 |
| `wc-channel` | 通道写线程（唯一写者、事务内取号）、广播总线、游标消费 |
| `wc-llm` | Provider 抽象与协议实现（OpenAI 兼容 / Anthropic / Google / Bedrock）、角色运行时、目录与计价 |
| `wc-tools` | 内置工具、风险档、作用域、输出截断、审批门、输出边界、CLI-tool、MCP 客户端 |
| `wc-agent` | 执行管理器（流式 + 工具循环 + 计划/验收）、三管理器统一压缩、digest、预算/循环/升级、记忆抽取、提示资源注入 |
| `wc-server` | Axum 路由、SSE、来源/CSRF/Host 守卫、鉴权、审批/问答登记表、记忆/提示资源/信任门、导出与回放 |
| `wind-chalk`（二进制） | CLI 解析、日志、doctor、serve 装配、维护子命令（gc/export/import/token） |
| `web/` | 零构建前端（原生 ES Modules：工作台 / 任务白板 / 审批工作台 / 角色 / 用量 / 数据通道 / 运行回放 / 记忆 / 诊断 / 计划证据 / 设置；`routes.js` 集中路由，`dom.js` 统一 DOM 构造） |

## 许可

本项目自有代码采用 [MIT License](LICENSE)。第三方依赖许可见 `NOTICE.md`。未包含任何 AGPL 代码（`scripts/check-license.ps1` 检查）。
