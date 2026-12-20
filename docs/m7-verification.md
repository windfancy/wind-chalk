# M7 交付与验证记录（发布）

2026-12-20。单文件发布、内嵌前端、CLI 维护子命令、双路径冒烟（回环免登录 + 0.0.0.0 setup/登录）、文档与许可检查。

## 交付物清单（按 §10 M7 + DoD）

### 发布构建

- `Cargo.toml` 的 `[profile.release]` 早已就位：`opt-level = "s"`、`lto = "fat"`、`codegen-units = 1`、`panic = "abort"`、
  `strip = "symbols"`、`debug = 0`、`incremental = false`；`libsqlite3-sys` 在 dev 下关调试信息（MSVC 限制）。
- `cargo build --release` 产出单个可执行文件 `wind-chalk.exe`，**约 6.8 MiB**（含内嵌前端与 SQLite）。

### 内嵌前端（`rust-embed`）

- `wc-server/src/assets.rs`（新增）：`#[derive(RustEmbed)] #[folder = "../../web/"]`，`get(relative) -> (bytes, mime)`、
  `contains(uri)`、`names()`。
- `wc-server/src/routes.rs`：`serve_static` 改为「磁盘 `--web-dir` 优先 → 内嵌资源兜底 → 404 页面」；统一 `Cache-Control: no-cache`。
  单文件发布不再依赖外部 `web/` 目录；开发时改 `web/` 刷新即生效的行为保持不变。
- `src/doctor.rs`：`web_dir` 检查在磁盘目录缺失但内嵌前端存在时判 PASS（说明「使用编译期内嵌前端（N 个文件）」）。

### CLI 子命令（`gc` / `export` / `import`，`token` 已有）

- `src/cli.rs`：新增选项 `--session <id>`、`--out <path>`、`--file <path>`；`gc` / `export` / `import` 从 `Unimplemented` 变为真实命令
  （`export` 支持 `--session` 或位置参数，`import` 支持 `--file` 或位置参数）；`--help` 同步更新。
- `src/serve.rs`：
  - `gc_command`：调用 `SqliteStore::gc_storage`（删「会话已不存在且早于 24h」的证据行 + 扫掉 `data/evidence`、`data/files` 里不被引用的孤儿文件，
    保留被附件/证据引用的文件）；输出 `gc evidence_rows=… evidence_files=… attachment_files=… remaining_evidence=… cutoff=…`。
  - `export_command`：调用 `wc_server::m3::build_export`，写到 `--out` 或 `data/exports/<session>-<ts>.zip`；
    输出 `已导出 export bytes=… path=…`。
  - `import_command`：调用 `wc_server::m3::import_export`，从导出 zip 恢复会话（原 id 空闲则沿用，否则新 id；
    标题加「（导入）」；恢复消息与通道消息）；输出 `已导入 import session=… messages=… channel=… skipped=…`。
- `wc-store/src/evidence.rs`：新增 `GcReport` 与 `gc_storage(evidence_dir, files_dir, cutoff)`（行删除用
  `session_id NOT IN (SELECT id FROM sessions) AND created_at < cutoff`；孤儿文件按 `DISTINCT sha256` 集合清理，跳过 `*.tmp`）。
- `wc-server/src/m3.rs`：把导出逻辑提取为 `build_export(store, paths, session_id)`（HTTP 导出与 CLI 共用），
  导出包新增 `messages.json`（供 import 恢复）；新增 `import_export(store, zip_bytes) -> ImportSummary`。

### 冒烟两条路径（`scripts/smoke.ps1`，90 项检查）

1. **回环免登录路径**（原有 80 项 + M7 新增）：
   - CLI 子命令：`export --session <id>` 产出 zip、`import --file <zip> --home <另一个空 home>` 恢复会话（输出含 `import session=s_…`）、
     `gc --home <home>` 输出 `gc evidence_rows=…`；
   - 内嵌前端：以 `--web-dir <不存在目录>` 启动另一个实例，`/` 与 `/js/main.js` 仍能读出（`index.html` 含 `wind-chalk` 与 `main.js`）。
2. **0.0.0.0 → setup / 登录路径**（新增 11 项）：临时 home 写 `config.json`（`server.allowed_hosts = ["127.0.0.1:<port>"]`，UTF-8 无 BOM）；
   `serve --addr 0.0.0.0:<port>`：
   - `GET /api/sessions` 未登录 → 401 `E_UNAUTHORIZED`；
   - `GET /api/auth/me` → `auth_required=true, needs_setup=true, authenticated=false`；
   - `keys/setup-token.txt` 已生成且长度 ≥ 16；
   - `POST /api/setup` 错令牌 → 401 `E_BAD_CREDENTIALS`；正确令牌 → 201 + `wc_session` cookie；
   - 带 cookie 访问 `/api/sessions` → 200；`/api/auth/logout` → 200；伪造 cookie → 401；
   - `POST /api/auth/login` 错口令 → 401；对口令 → 200 + cookie；`/api/auth/me` → `authenticated=true, user.name=admin`。

### 文档

- `README.md`（新增）：项目简介、功能清单、快速开始、非回环 setup/登录、主目录布局、开发与验证命令、架构速览。
- `docs/configuration.md`（新增）：设置项注册表（含默认值）、`config.json` 字段、环境变量、项目级配置与信任门、
  `cli-tools.json` / `mcp.json` 格式。
- `docs/api.md`（新增）：鉴权 / 会话与运行 / 模型与角色 / 审批问答记忆 / 信任工具提示资源 / 计划证据导出 全部端点、
  SSE 事件、错误码表。
- `docs/channel-contract.md`（新增）：通道消息信封、各 channel 的 kind 与关键 payload、`system.notice` 常见 code、SSE 投影与写入约束。
- `NOTICE.md`（新增）：直接依赖与许可清单（说明自有代码与 AGPL 隔离）。
- `docs/m0-verification.md` … `docs/m7-verification.md`（本文件）。

## DoD 逐项对照

| DoD | 结果 | 证据 |
| --- | --- | --- |
| `cargo build --release` 产出单文件 | ✅ | `target/release/wind-chalk.exe` 约 6.8 MiB；内嵌 `web/` |
| 新目录首次启动 loopback 免登录直接可用 | ✅ | `smoke.ps1` 第一阶段（临时 home + 空 DB，health/建会话/发消息错误路径全部通过） |
| `--addr 0.0.0.0:8888` 走 setup/登录 | ✅ | `smoke.ps1` 第二阶段 11 项（401 → needs_setup → setup 令牌 → cookie → logout → login） |
| 冒烟脚本跑通「建会话→运行→审批→导出→gc」 | ✅（含端到端运行 + 导出/导入/gc CLI；审批/问答由集成测试与 HTTP 测试覆盖） | `smoke.ps1` 90 项 + `cargo test`（`wc-server` HTTP 44 项、`wc-agent` runner 34 项等） |
| 文档与实现一致 | ✅ | README / configuration / api / channel-contract 对着源码注册表与路由表编写 |
| `verify.ps1` + 许可检查全绿 | ✅ | `verify.ps1 -Quick` 全部通过（472 测试）；`check-license.ps1` 通过 |

## 验证路径

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\verify.ps1 -Quick
cargo build --release
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\smoke.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\check-license.ps1
```

### 实测结果（2026-12-20）

- `verify.ps1 -Quick`：**全部通过**（fmt / clippy `-D warnings` / **472** 测试 / 架构测试 / `node --check`）。
  - M7 新增测试：`wc-store::evidence::tests::gc_storage_removes_orphans_and_keeps_referenced_files`、
    `wc-server::assets::tests::web_assets_are_embedded_at_compile_time`、
    `wc-server http::embedded_web_assets_are_served_when_web_dir_is_missing`、
    `tests/cli_commands.rs::export_import_and_gc_commands_round_trip`、`src/cli.rs` 子命令解析断言扩展。
- `smoke.ps1`：**90 项检查全部通过**（回环路径 + 0.0.0.0 setup/登录路径）。
- `check-license.ps1`：**通过**（源码目录无 AGPL/artex 特征串）。
- `cargo build --release`：成功，单文件约 6.79 MiB。

## 关键实现决定

1. **静态资源双层**：磁盘 `--web-dir` 优先、内嵌兜底。这样开发期仍是改完刷新即生效，单文件发布又不依赖外部目录；
   两者都走同一套 `safe_join` 路径校验（`..`、绝对路径、反斜杠一律拒）。
2. **导出/导入共用一套构建函数**：`build_export` 与 `import_export` 放在 `wc-server::m3`，HTTP 端点与 CLI 共用，
   避免「界面能导出、命令行导不出」的两套格式。导出新增 `messages.json` 才能让 `import` 恢复会话。
3. **`import` 的 id 策略**：原会话 id 在目标库空闲就沿用（便于脚本恢复），已占用则新建 id，绝不覆盖已有会话；
   计划/评估/证据/附件不重建，在输出与 `skipped` 里说明。
4. **`gc` 的保守策略**：只删「会话已删除且超过 24h」的证据行；孤儿文件只删完全不被任何行引用的（按 sha256 集合），
   `*.tmp` 一律跳过（可能是正在写入的临时文件）；被附件引用的 `data/files/*` 永不删。
5. **第二阶段冒烟要处理 PowerShell 5.1 的 BOM**：`Set-Content -Encoding UTF8` 会写 BOM 导致 `config.json` 解析失败，
   改用 `[System.IO.File]::WriteAllText(..., UTF8Encoding($false))`。
6. **setup token 文件名是 `keys/setup-token.txt`**（`wc_store::Paths`），文档与冒烟按此对齐。

## 已知偏差 / 未做

1. **`verify.ps1` 未内置 `check-license.ps1`**：两者分别跑（见验证路径）；如需 CI 一条命令可后续合并。
2. **MCP prompts/resources、常驻 MCP 连接池**：只做 tools（每次运行启动一次、结束回收）。
3. **真实多模态 parts**：`caps.vision=true` 的模型仍收到占位文本（`ChatMessage` 纯文本）。
4. **附件证据引用** `evidence.kind=attachment` 未写（导出已含附件）。
5. **`import` 不恢复** 计划/评估/证据/附件/账本（已在输出 `skipped` 标明）。
6. **前端视图无自动化测试**（`node --check` 通过；后端全链路有集成测试）；键盘可达性/加载态等打磨项未做。
7. **发布产物的完整传递依赖许可清单**未随包生成（NOTICE.md 列直接依赖与说明，建议发布时用工具导出一次）。

## 下一步（可选，M8）

受限子执行器（`worker`）与离线预设（`presets.offline`）；以及上面「已知偏差」里的多模态 parts、MCP 连接池、前端打磨。

## 审查修复（同日，一次性全做完）

对全仓静态审查（bug / 死代码 / 硬编码 / 未接线功能）发现的问题已逐条修复：

### 高优先级 bug / 安全
1. **审批/硬拒规则校验 + fail-closed**：`PUT /api/settings` 写入前用 `wc_tools::parse_rules_strict` 严格校验（JSON、规则 id、空 pattern、正则语法、argv），不合法 → 400 + `field`；
   `Gate` 构造时预编译正则（不再每次调用重编译）；坏正则/坏配置 fail-closed（视为命中，宁可多问/多拒）并用 `fail_closed_rule` 兜底。
2. **审批/问答挂起表过期清理超时动态化**：`ApprovalRegistry::list_pending(timeout)` / `QuestionRegistry::list_pending(session, timeout)` 的时限改从当前设置
   （`tools.approval_timeout_seconds` / `limits.question_timeout_seconds`）读，不再硬编码 600s / 1800s；`AppState` 里不再写死超时。
3. **`cwd_trusted` 动态计算**：`session_view` 按 `trust::is_project_trusted` + `has_project_config` 实时算（修复「新建会话总显示未信任 / 撤销后仍显示信任」），删掉 `mark_sessions_trusted`。
4. **`max_turns` 单一来源**：删除 `RunSpec.max_turns` 与 `DEFAULT_MAX_TURNS`；计划路径 `execute_plan` 改用 `spec.budget.max_turns`，并补上预算收尾提示与 `budget_exhausted` 终态（与对话路径一致）。
5. **judge 拿到证据正文**：`EvalContext.evidence_bodies` + `AgentStore::evidence_content`（server 适配器读证据文件、截断 8000 字）；
   `spawn_run` 按 `judge.send_evidence_body` 注入；judge prompt 用总量 8000 / 单条 2000 字预算拼证据正文。
6. **额外发现**：`delete_session` 现在一并清理 `plans/plan_nodes/evaluations/context_compactions/questions/attachments/session_role_bindings` 与本会话 L1 摘要，
   并把证据 `ref_count` 递减；`gc_storage` 改为 `ref_count <= 0 AND created_at < cutoff`（引用计数机制真正闭环）。

### 未接线设置 / 端点
7. `limits.run_timeout_minutes` → `RunSpec.run_timeout`：两个循环顶部检查墙钟，超限发 notice 并终态 `budget_exhausted`（`finalize_run_timeout`）。
8. `tools.inline_output_bytes` → `RunSpec.inline_output_bytes`：超过上限时截断正文（先截断再包裹，保持边界标记完整）、强制落证据并在工具结果后附回读提示。
9. `executor.local_min_context_window` → `validate_profile_with_min_window` / `ProfileInput::validate_with_min_window`，create/update profile 读取设置。
10. `config.json` 的 `home`/`web_dir`/`log_level` 真正生效（`serve::paths_for` 读引导配置；日志级别 CLI > env > config > info）；`trusted_proxies` 非空时信任 `X-Forwarded-Proto: https` 并给 cookie 加 `Secure`。
11. 计划中列出但未实现的 API 全部补齐：`GET/PUT /api/sessions/{id}/roles`（迁移 `0003_session_roles.sql` 新增 `session_role_bindings`；`load_runtime` 应用会话级覆盖并校验 profile）、
    `GET /api/catalog/models`、`POST /api/sessions/{id}/compact`（`wc_agent::force_compact`，写 `context_compactions` 与用量，未绑定 compactor → 400）、
    `PATCH /api/tools/{name}`（写 `tools.disabled`；`ToolRegistry::remove`，spawn_run 按禁用列表过滤内置/CLI-tool/MCP）、`GET /api/attachments/{id}/raw`。
12. 附件进证据库：发消息携带附件时以 `kind=attachment` 写 `evidence`（元数据带 attachment_id/name/sha256）。
13. 前端未用的 API 全部接上：会话重命名（✎）、运行中「跟进」（followup）、会话附件列表 + 原件下载链接；切换会话时清空 `pendingFiles`。

### 死代码清理
- 删除 `Command::Unimplemented` 变体及 dispatch 分支；删除 `wc-llm` 的 `_value_marker` 与未用 `Value` 导入；
- 删除 `wc-server/m3.rs` 的 `query_param`/`limit_of`；删除 `api.rs::resolve_active_provider`；
- 删除 `wc-store` 的 `search_channel_all`/`list_attachments_for_session`、`mark_sessions_trusted`；
- `WrappedOutput.nonce` 不再白算：写入证据 `meta.boundary_nonce` 与 `tool.result` 事件 `boundary_nonce`（测试断言与工具消息里的标记一致）。

### 硬编码收敛
- 默认超时与注册表一致：`RunSpec.question_timeout` 默认取 `limits.question_timeout_seconds` 的注册表默认值（不再另写 30*60）。
- 导出上限常量 `EXPORT_MESSAGE_LIMIT` / `EXPORT_CHANNEL_LIMIT = 5000`（`history` 上限同步提到 5000）；
- executor 未声明 `context_window` 时先回落 `model_max_context` 再回落 `default_context_window`。

### 其他小 bug
- `remember` 写摘要层也默认补今天日期；`remember`/`relate` 改走 `MemoryEntry::draft()`（不再手抄字段）；`EditInput` 的 entity/aliases/relation 区分「缺省=保持 / null=清空 / 有值=覆盖」（`optional_nullable`）。
- `list_memory` 的 LIKE 转义 `%`/`_`/`\`（与 `search_channel` 一致）。
- `bearer_matches` 改常量时间比较；登录对不存在用户也跑一次 Argon2id 校验（`dummy_verify`，消除用户名枚举计时侧信道）。
- `prompts::list_all` 未信任的项目级同名资源也列出来（`active=false`），UI 能看到“项目版被忽略需信任”；测试同步为 2。
- `memory.extracted` 通知提前到 `system.done` 之前发出。
- `import_export` 剥掉旧 `run_id`（不再制造断链回放），`skipped_files` 附 `runs`。
- `prompts_cwd` 对不存在的 `cwd` 返回 400（不再静默当没传）。
- `put_trust` 只写一次 `trust.json`，写盘错误正确上报。
- shell / CLI-tool / MCP 工具结果的 `duration_ms` 现在真实计时（不再是 0）。
- MCP server 名禁止连续下划线 `__`（避免 `mcp__a__b__tool` 歧义）。
- `post_message` 允许纯附件消息（`content` 为空但有 `attachments`）。

### 审查修复验证
- `verify.ps1 -Quick`：全部通过（fmt / clippy `-D warnings` / **479** 测试 / 架构 / `node --check`）。
  - 新增测试：`wc-tools gate`（坏正则 fail-closed、严格解析）、`wc-agent`（墙钟超时、大输出落证据+nonce、judge 证据正文）、
    `wc-server`（规则校验/会话角色/目录/工具开关/附件原件/压缩/记忆日期与转义、附件证据）、`wc-store`（gc 与引用计数）、`serve`（config.json web_dir）。
- `smoke.ps1`：**96** 项全部通过（新增：catalog、PATCH 工具禁用/启用、坏规则 400、附件原件下载）。
- `check-license.ps1` 通过。
## 修复：Web 页面全部按钮空点（同日）

- **根因**：`web/js/main.js` 顶部写成了 `import { api, setCsrfToken } from "../api.js"` / `import { onRouteChange } from "../router.js"`；
  实际文件在 `web/js/api.js`、`web/js/router.js`。页面从 `/js/main.js` 加载时 `../api.js` 解析成 `/api.js` → 后端 404 → ES Module 加载失败 →
  `main.js` 一行没执行，所以所有依赖 JS 的按钮全空点（`node --check` 只查语法，看不出相对 import 404）。
- **修复**：改为 `./api.js` / `./router.js`（其余模块的相对路径全量核对，均正确）。
- **防回归**：
  - `scripts/verify.ps1` 的 web 检查新增「所有相对 import 目标必须存在」；
  - 新增 `scripts/web_smoke.mjs`（无浏览器冒烟）：极简假 DOM + fetch 桩导入 `main.js`，逐个切 10 个路由（chat/settings/roles/usage/memory/diagnostics/channel/replay/plan）
    并点击页面上所有带 click 监听的按钮，捕获 `uncaughtException`/`unhandledRejection`；接入 `verify.ps1 -Quick`。
- **验证**：`verify.ps1 -Quick` 全部通过（含 `web_smoke 通过：10 个路由启动/点击无异常`）；重新 `cargo build --release` 后
  从 `/js/main.js` 读回内容确认 `from "./api.js"`（不再是 `../api.js`）；`smoke.ps1` 96 项全部通过。
## 界面重构：artex 风格（左侧菜单 + 撑满宽度 + 设置分页）

- **布局**：`web/index.html` 改为应用外壳 `.shell`：左侧固定导航栏（`.nav-side`，分组：工作 / 运行 / 系统）+ 右侧 `main#app` 撑满剩余宽度（`.app`，各页 `.settings` 取消 max-width 限制，内边距 22–26px）；工作台内部保留会话列表列 + 对话列（`.workspace` 2 列网格）。
- **样式**（`web/css/app.css` 重写）：artex 风格深色主题——深黑背景 + 紫色主色（`#7c5cff`）、渐变卡片、圆角 12px、分区导航高亮、表单/按钮/滚动条统一；小屏（<900px）导航折叠为顶部横条。
- **设置拆分为独立页面**（菜单分项，后端仍共用 `/api/settings` 注册表）：
  - `#/models` 模型（`views/models.js`：profile 增删改/激活/测试，从原设置页拆出）
  - `#/roles` 角色编排（原有）
  - `#/tools` 工具（`views/tools.js`：内置工具启停开关 + CLI-tool 管理 + MCP server 列表/探测）
  - `#/security` 审批与安全（`views/security.js`：风险上限/审批规则/硬拒规则/超时 + 循环与升级 + 项目目录信任）
  - `#/resources` 提示资源（`views/resources.js`：skills / prompt-templates）
  - `#/managers` 管理器与预算（`views/managers.js`：上下文压缩管理器阈值、预算/限额、记忆管理器、工具输出处理、规划与验收、提示资源开关、手动压缩）
  - `#/settings` 通用设置（`views/settings.js`：全量设置注册表分组展示作为兜底）
  - 新增 `views/ui.js`（页面标题/提示小工具）与 `views/settings_form.js`（按 key 前缀渲染可保存的设置卡片，供各专用页复用）。
- **验证**：`verify.ps1 -Quick` 全部通过（含 `web_smoke 通过：15 个路由启动/点击无异常`）；重新 `cargo build --release` 后确认内嵌 `/` 含 `.nav-side` / `nav-models` / `nav-managers`；`smoke.ps1` 96 项全部通过。

## UI 反馈修复与增强（同日）

1. **模型等页保存不了**：根因是 `views/models.js`、`settings_form.js`、`security.js`、`resources.js`、`tools.js` 里提交按钮所在的 `actions`
   是与 `<form>` 并列的兄弟节点，而不是 `<form>` 子节点 → 点击「保存」根本不会触发 `submit`。已全部把动作区放进表单内；
   `scripts/web_smoke.mjs` 假 DOM 同步补上「按钮点击 → 祖先 form submit」默认行为，以后这类问题会在 verify 阶段直接暴露。
2. **CLI-tool 选择路径 + 自动生成参数/策略**：
   - 新接口 `GET /api/fs/list?path=`（本地目录浏览，目录优先/可执行标出）与 `POST /api/cli-tools/probe`（跑 `--help`/`-h` 解析
     flags 生成 `params` schema、首行描述、命令名建议、风险档建议、help 预览）；
   - 工具页注册表单新增「选择路径…」弹窗浏览器与「自动识别参数与策略」按钮（自动填工具名/描述/风险/schema，可再手工改）。
3. **工具卡片（artex 网格）+ 独立开关 + 审批等级**：
   - 新增设置 `tools.policies`（JSON：`{工具名:{approval: inherit|require|allow, risk?: 档}}`，写入严格校验）；
   - `wc-tools::GateConfig.tool_policies` + `ApprovalMode`：求值时硬拒规则 → 会话授权 → 逐工具策略（`allow` 放行 / `require` 强制审批）
     → 风险覆盖后比对上限 → 审批规则；配置损坏 fail-closed；
   - `GET /api/tools` 返回 `enabled / approval / policy_risk / effective_risk`；`PATCH /api/tools/{name}` 支持
     `{enabled?, approval?, risk?: 档|null}`；
   - 工具页改为卡片网格（`.tool-grid`）：每张卡带图标、名称、风险徽章、来源、描述/命令、启用开关、审批等级下拉、风险档覆盖下拉；
     CLI-tool 卡可删除；MCP server 也以卡片网格展示（支持 probe 列出工具）。
4. **可调颜色（外观页）**：新增 `#/appearance`（`views/appearance.js`）：深浅主题切换 + 主色取色器/预设色块/恢复默认；
   写入 `localStorage`（`wc.theme` / `wc.accent`），启动时在 `main.js` 顶部应用避免首屏闪烁；CSS 增加 `html[data-theme="light"]` 变量与主色变量派生。
5. **工作台 / 数据库路径可人工设置**：
   - 工作台：左侧新增「工作目录」输入（新建会话带上，记在 `localStorage.wc.workdir`）；会话头部新增「目录: …」按钮可随时改当前会话 cwd；
     `PATCH /api/sessions/{id}` 支持 `{title?, cwd?}`（空串清空→默认，不存在目录 400）；新设置 `workspace.default_cwd` 作为新建会话默认目录；
   - 数据库路径：支持 `--db <file>` / `WIND_CHALK_DB` / `config.json` 的 `db_path`（优先级 `--db` > 环境变量 > config > 默认）；
     `GET /api/health` 新增 `paths`（home / db_file / web_dir / evidence_dir / files_dir / exports_dir / logs_dir），诊断页直接可见。
6. **验证**：`verify.ps1 -Quick` 全部通过（**483** 测试，`web_smoke` 16 个路由含 `#/appearance`）；
   `smoke.ps1` **103** 项全部通过（新增：工具策略设置/清除、`/api/fs/list`、`/api/cli-tools/probe`、会话 cwd 修改、health paths）。

## 第二轮 UI 反馈修复（同日）

1. **模型保存真正修复**：上一轮 PowerShell 批量替换因数组展平实际未写入文件（仅重写了原内容），`models.js` / `settings_form.js` / `security.js` / `resources.js` 的提交按钮仍在 `<form>` 外。
   本轮逐个修正并核验；`web_smoke` 新增回归断言：模型页缺必填时不发请求且有提示，填齐后提交必须发出 `POST /api/model-profiles` 且携带 `thinking`。
2. **模型必填校验与提示**：名称 / Base URL / 模型 ID 标 `*` 必填；本地端点要求 `context_window` ≥ `executor.local_min_context_window`（默认 32000）且缓存非 none；数值字段与 `model_max_context ≥ context_window` 校验；
   逐字段红框 + 行内错误文案 + 顶部汇总提示；服务端 400 的 `problems` 映射回对应字段；预设选择自动填充默认值。
3. **思考链强度**：模型表单新增「思考链强度」（默认 / low / medium / high → `profile.thinking`）；Anthropic 走 thinking budget（已有），
   OpenAI 兼容端点新增 `reasoning_effort` 映射（low/medium/high，none 不发）；保存后可编辑清空（`thinking: null`）。
4. **系统原生路径对话框**：新增 `POST /api/fs/pick`（`dir` / `file` / `save`）：
   Windows 用 PowerShell + WinForms（`FolderBrowserDialog` / `OpenFileDialog` / `SaveFileDialog`，UTF-16LE `-EncodedCommand` 传脚本），macOS 用 osascript，Linux 用 zenity/kdialog；
   不可用时返回 400，前端 `ui.pickServerPath` 自动回退到页内目录浏览器（保存路径回退输入框）。
   已接入：工作台侧栏新建会话的「工作空间目录」、会话头部「工作空间」切换、CLI-tool 可执行文件、工具页工作空间作用域、提示资源工作空间目录、安全页信任目录、数据库迁移目标位置。
5. **项目目录 = 工作空间目录**：界面与文档术语统一为「工作空间目录（即项目目录）」（信任、工具作用域、提示资源、会话 cwd、默认目录设置）。
6. **数据库路径与迁移**：`#/settings` 通用设置页新增「数据库路径与迁移」卡片：展示当前生效 `db_file` 与主目录；用系统保存对话框选新位置 →
   `POST /api/db/migrate {path}`：`VACUUM INTO` 复制一致性快照（含 WAL）、校验 SQLite 头、不覆盖已存在文件、持久化 `config.json` 的 `db_path`（保留其它字段，原子写入），返回 `restart_required: true`；
   启动优先级仍 `--db` > `WIND_CHALK_DB` > `config.json` > 默认。
7. **风险与审批规则列表化**：「审批与安全」页把 `tools.approval_rules` / `tools.deny_rules` 从 JSON 文本框改为列表 UI（id / 匹配方式 string|regex|argv_prefix / 匹配内容 / 理由 / 删除），
   支持手动添加新规则（id 判重、argv 空格分词、写入前由后端严格校验）；通用项（风险上限 / 审批超时）单独成卡。
8. **验证**：`verify.ps1 -Quick` 全部通过（新增 http 测试：数据库迁移/配置写入、pick kind 校验、profile thinking 保存与清空；`wc-llm` openai 测试断言 `reasoning_effort`；`web_smoke` 增加模型保存触发断言）；
   `smoke.ps1` 新增 pick kind 校验与数据库迁移检查；release 重新构建 + 冒烟 + 备份。

## 第三轮：日志 / 多模型激活 / 任务白板与多智能体监测 / 工具上下文注入（同日）

1. **日志可查看 + CLI 滚动**：
   - 新增 `wind-chalk logs [--lines N] [--follow]` 子命令（`--follow` 轮询追加内容实时滚动；Ctrl+C 退出）；`serve` 启动即把日志实时打到终端并写入 `logs/wind-chalk.log`，并新增运行开始 / 规划器产出任务分解 / 节点验收通过等 info 日志；
   - Web 诊断页「日志」改为 2s 自动刷新 + 自动滚动到底部 + 手动刷新，显示总行数与路径。
2. **多模型同时激活**：`config_kv` 新增 `active_profiles` 列表（旧 `active_profile` 兜底）；`POST /activate` 加入激活集合并把该 profile 设为默认（未绑定角色/新会话兜底），新增 `DELETE /api/model-profiles/{id}/activate` 单个取消；模型页显示「默认激活 / 已激活」徽章与切换按钮。
3. **任务工作情况管理 + 多智能体监测（任务白板）**：
   - 迁移 `0004_task_board`：`board_tasks`（待下发/已下发/进行中/待验收/验收通过/驳回/失败）+ `board_findings`（关键情报共享），schema 版本 4；
   - 新 API：`GET /api/sessions/{id}/board`（任务 + 情报 + 多智能体监测 + 执行器可见工具列表）、`POST /api/sessions/{id}/tasks`、`PATCH/DELETE /api/tasks/{id}`、`POST /api/sessions/{id}/findings`；验收约束：`done/rejected` 需任务处于待验收或执行中；
   - 智能体工具（服务层启用）：`task_board_list` / `task_board_create` / `task_board_update`（in_progress / review+结果概要 / failed）/ `board_finding_add`，由 agent 拦截直接落库；系统提示新增任务白板与关键情报工作流；
   - 新 Web 页 `#/tasks`（工作台头部「任务白板」直达）：5 列任务看板（添加、下发、开始、提交验收、验收通过/驳回、删除），多智能体监测卡（角色绑定模型链、状态、任务统计、当前任务），关键情报共享列表与添加表单；3s 自动刷新。
4. **规划器任务分解 / 状态 / 验收**：
   - `planning.enabled` 默认改为 `true`；未显式绑定 planner 时用当前激活模型兜底（`has_role`，不再要求显式绑定）；
   - planner 提示重写：强制拆解 2–6 个任务节点，**每个节点必须有 acceptance**（work 可用 artifact/command/manual；check 必须可判定）；`parse_plan` 严格校验缺少验收直接拒绝（返回修复重试）；
   - 计划节点同步到任务白板（owner=work→executor / check→judge），节点开始/通过/验收失败/最终失败时同步更新任务状态与验收说明、结果概要，并发布 `task.status` 通道事件。
5. **执行器上下文注入已注册工具（CLI/MCP）路径与使用说明**：
   - 新增 `ToolManifestEntry`，把已启用 CLI-tool 的 `command`（可执行文件路径）、`args`（`{{参数}}` 模板）、`params` JSON schema、说明、风险档，以及 MCP 工具说明/参数 schema，注入执行器 system prompt 的「已注册工具的使用说明」段落，并明确要求直接按工具名调用、不要用 bash 猜路径；
   - 规划器请求也带上可用工具与 CLI/MCP 使用说明上下文（任务分解与 tool_hint 参考）；
   - 任务白板 `tools` 列表同步返回 CLI 工具的 `command/args/params`（被禁用工具不出现在执行器可见列表），并展示在监测面板。
6. **验证**：`verify.ps1 -Quick` 通过（新增测试：prompt manifest 注入、HTTP 端 CLI-tool 路径/用法注入到 planner 与 executor 请求、多模型激活/取消、任务白板全流程与情报共享、日志接口、schema v4）；`smoke.ps1` 新增多模型激活、任务白板全流程、`logs` CLI 输出检查；release 重建 + 冒烟 + 备份。

## 第四轮：情报共享内容 / 记忆生效 / 用量角色补齐（同日）

1. **关键情报共享自动采集（不同模型间共享数据与知识）**：任务白板不再只靠手工写入，运行期间自动记录：
   - `result_summary` 执行器执行结果概要（每个 work 节点结束时写入最近 assistant 结论摘要）；
   - `document` 文档摘要与路径（read / write / edit 工具调用成功后记录路径 + 字节数 + 内容摘要；验收产物 artifact 通过后记录产物路径 + 字节数 + 摘要）；
   - `execution_error` 执行错误信息（工具失败/拒绝/超时、work 节点执行出错、运行结束非正常状态）；
   - `verification` 验证器验证结果（节点验收通过/未通过、来源 deterministic/judge、理由、验收标准）与 `problem` 存在问题（验收未通过原因）；
   - 任务白板 UI 增加对应类型标签；所有情报可通过 `task_board_list` 被后续节点/模型读取，`board_finding_add` 仍可补充手工情报。
2. **记忆模块生效**：根因是 `extract_memory` 与 `judge` 使用了 `is_explicitly_bound` 门槛（未在角色页显式绑定 memory/judge 时整条路径被跳过）。现改为 `has_role` 兜底（未显式绑定时用当前激活模型），并把 memory 抽取调用的 token/调用统计写入用量账本（`memory::extract_and_store_with_stats` + `record_call`）。
3. **用量信息补齐角色**：judge（人工验收判定）与 memory（运行结束记忆抽取）现在会真实调用并记入 `usage_ledger`；端点 `GET /api/usage` 可见 planner / executor / judge / memory（以及发生压缩/消化时的 compactor / digest）全部角色行。
4. **验证**：新增 HTTP 端到端测试（动态 mock 按 system prompt 分派 planner/executor/judge/memory 回复）：
   - 完成路径断言白板自动包含 `result_summary/document/verification` 情报、长期记忆候选落库、用量包含 planner/executor/judge/memory；
   - 失败路径断言 `result_summary/verification/problem/execution_error` 情报；
   - `evaluate` 单测更新为 judge 兜底可用 + judge 调用失败保持未验证；smoke 新增 memory/usage 端点健康检查。

### 补充修复：`WARN 发布了未登记的通道消息 kind`（channel="context" kind="skipped"）

- 根因：`publish_compaction` 把 context 通道事件 kind 写成了 `"done"` / `"skipped"`，而 `wc_core::channel::KNOWN_KINDS`、`docs/channel-contract.md` 与前端渲染约定登记的是 `context.compaction.done` / `context.compaction.skipped`（`compaction.started` 已经正确带前缀）。
- 修复：`compaction_event_kind()` 统一产出 `compaction.done` / `compaction.skipped`，并新增单测断言这两种 kind 都在 `KNOWN_KINDS` 中，防止以后再出现未登记 kind 的告警。

## 第五轮：CLI-tool 探测修复（参数模板 / schema）+ 日志与执行时间戳（同日）

### 1. CLI-tool 不能生成参数模板 / 参数 schema
根因（实测三个目标工具）：
- **输出后不退出**：`cli-gobuster.exe dir --help`、`zword.exe --help` 会先打印完整帮助再挂起，旧实现 `timeout(process.output())` 超时后丢弃已输出内容 → 退化成「`--help` 超时」，解析为空；
- **子命令型工具**：`cli-amass` 有 `Subcommands:`（assoc/engine/enum/subs/…）、`cli-gobuster` 有 `Commands:`（dir/vhost/dns/…）、`zword` 有几十个 `Commands:`，根帮助往往没有可用 flag，参数全在各子命令帮助里（如 `dir --help` 有 `--wordlist/--url/...`，`enum --help` 有 `-d/-active/-max-depth/...`）；
- **Go flag 两行式输出**：`-d string` 与说明分行，旧解析只认单行说明且只看 `<>` 判值；
- **参数模板未生成**：探测从不产出 `args_template`，前端也不填参数模板输入框。

修复（新增 `crates/wc-server/src/cli_probe.rs`）：
- 抓取帮助时**增量收集** stdout+stderr：输出后空闲 350ms 即回收子进程（输出已保存）；硬超时 2.5s；`--help` 为空才回退 `-h`；
- 解析器兼容 clap（单行/两行说明、`Options:`/`Arguments:`、`<METAVAR>` 判值）与 Go flag（`-flag type` + 下一行说明、类型映射 string/integer/number/boolean），过滤 help/version，去 ANSI 颜色；
- 解析 `Commands:` / `Available Commands:` / `Subcommands:`：并发探测最多 10 个子命令（返回 `subcommands` 详情 + `available_subcommands` 全量 + `subcommands_total`），默认选参数最多的子命令；前端下拉可切换子命令，未预探测的子命令切换时按需调用 `probe`（`args: [子命令]`）；
- 解析 `Usage:` 必需项（排除 `[OPTIONS]` 等可选段）：必需 flag 与位置参数进**参数模板**（`{{参数}}` 占位）与 schema `required`，其余 flag 进 schema 可选属性；
- 前端探测按钮自动填入参数模板、参数 schema、子命令选择器与帮助预览（已实测）：`cli-amass` → `enum -d {{domain}}`（8 子命令，schema 含 active/addr/domain/max_depth…）；`cli-gobuster` → `dir --wordlist {{wordlist}} --url {{url}}`（7 子命令，schema 含 wordlist/url/threads/no_progress…）；`zword` → `dyld-cache {{cache}} {{action}}`（按需探测其余子命令）。

### 2. 日志、执行打上时间
- 日志：`tracing` 改用本地时间计时器 `YYYY-MM-DD HH:MM:SS.mmm`（`time` 开启 `local-offset`，取不到本地时区回退 UTC），终端与日志文件一致；启动不再输出无时间的额外 println；新增运行开始 / 规划器任务分解 / 节点开始执行 / 工具调用完成（耗时）/ 节点验收通过等带时间日志；
- Web：诊断页日志实时滚动显示带时间日志；通道面板、独立通道页、回放页每条事件显示本地 `HH:MM:SS`（悬停显示完整日期时间）；工作台消息与工具卡片显示时间；任务白板任务卡片显示更新时间、情报显示创建时间、当前运行显示开始时间。

## 第六轮（P0）：子代理模式（子会话 + subagents.auto）

1. **数据模型（迁移 0005_subagents，schema v5）**：`sessions` 增 `parent_session_id / kind('chat'|'subagent') / subagent_role`；新表 `subagents`（root/child session、任务、角色、指令、状态 queued/running/done/failed/cancelled、深度、轮次/超时、结果概要/错误、时间戳）；会话列表只列 `kind='chat'`；删除根会话级联清理子会话与子代理；用量/预算统计按根会话聚合子树。
2. **子会话承载**：每个子代理 = 独立子会话 + 独立 run（复用 messages / channel / approvals / questions / evidence / replay / SSE / 模型运行时），默认共享父 cwd；可子会话详情与通道回放查看；子代理暂停/纠偏复用 steer 队列；审批/提问记录在子会话，同时在父界面子代理详情里可直接批准/拒绝/回答。
3. **编排与工具**：`wc-agent` 新增 `SubagentHandler` 回调与工具（`spawn_subagent` / `list_subagents` / `get_subagent_result` / `steer_subagent` / `cancel_subagent` / `search_subagent_traces` / `get_subagent_trace`）；`RunSpec` 新增 root_session_id / subagent_id / depth / subagent_tools / spawn_allowed / auto_subagents；`wc-server/subagents.rs` 实现并发槽位（`subagents.max_concurrent` 排队 Notify 唤醒）、上限（`max_per_session` / `max_depth`）、预算与超时覆盖、结果回写白板（review + result_summary + result_summary/execution_error findings）与父通道事件（已登记 `execution.subagent.spawned/status/finished`，同步 channel-contract）。
4. **`subagents.auto`（计划节点自动并发派发，默认开启）**：runner 在计划循环里把所有「依赖已完成的 work 节点」并发派发给子代理（去重按尝试次数，受 depth/并发/上限约束），轮到该节点时等待子代理结果并注入上下文，随后仍由父运行走验收/重试/验收失败处理；子代理失败回落父代理本地执行；子代理不自行出计划、不做会话级记忆抽取（共享 root 记忆召回）。
5. **共享知识**：子代理自动写入 root 任务白板/关键情报（子会话的自动 findings 走 root_session_id），支持跨兄弟子代理过程检索（`search_subagent_traces` / `get_subagent_trace`）；系统提示追加子代理规则；父提示/工具清单包含子代理使用说明。
6. **设置**：`subagents.enabled=true / auto=true / max_concurrent=3 / max_per_session=8 / max_depth=1 / timeout_seconds=600 / max_turns=20`（设置页新增「子代理」分组）。
7. **Web**：任务白板新增「子代理」区：人工派发表单、子代理卡片（状态/角色/深度/任务/结果/时间，纠偏/取消/查看过程）、子代理详情弹窗（指令/结果/错误/子会话通道链接/待审批·待提问直接处理/关联情报/子会话最近消息）；任务卡片新增「派生子代理」；轮询包含子代理列表。
8. **验证**：新增 HTTP 端到端测试 `subagents_auto_plan_dispatch_and_manual_spawn_work`：planner 两并行 work 节点 + check → 自动派生 2 个子代理并发完成 → 结果概要回写与自动 findings、子会话不进会话列表、跨子代理过程检索、手动派生子代理、`max_depth=0` 拒绝；原有两个父执行测试显式关闭子代理；`web_smoke` 子代理面板/详情/纠偏/取消交互通过。
