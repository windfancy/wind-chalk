# M6 交付与验证记录（第一批）

2026-12-20。提示资源（skills / prompt-templates）与信任门接入、附件与图片占位、日志尾部、`doctor` 信任检查。
本批完成后 M6 还剩下 MCP/CLI-tool 加载器与管理页、通道面板增强、诊断页 UI、打磨（见末尾）。

## 交付物清单

### `wc-core`

- `settings.rs` 新增 `prompts.skills_enabled`、`prompts.templates_enabled`（Bool，默认 true；等价于 `--no-skills` / `--no-prompt-templates`）。

### `wc-server`

- `src/trust.rs`（新增）：把 M4 的信任逻辑从 `api.rs` 抽出来，并补齐 M6 语义：
  - `project_config_digest(dir)` 现在把 `mcp.json` / `cli-tools.json` **内容** + `skills/**`、`prompt-templates/**` 的**相对路径与文件内容**
    一起哈希（之前只哈希目录名列表，改内容不会失效）；
  - `has_project_config`（含 skills / prompt-templates 目录非空）、`is_project_trusted`（目录 + 摘要双匹配）、
    `approve` / `revoke` / `read_trust` / `write_trust`；`api.rs` 的 `/api/trust` 改用这里。
- `src/prompts.rs`（新增，§5.4）：
  - 发现：全局 `<home>/skills/<name>/SKILL.md` 或 `<name>.md`、`<home>/prompt-templates/<name>.md`；
    项目级 `<cwd>/.wind-chalk/{skills,prompt-templates}/…`（未信任不生效）；同名时项目级覆盖全局（未信任的项目级不会顶掉全局）。
  - frontmatter 解析（`description`），`PromptResource { name, kind, description, body, source, path, active, trusted }`。
  - `save_resource` / `delete_resource`（名字白名单 `[A-Za-z0-9_\-.]{1,48}`；skill 写 `<name>/SKILL.md`，template 写 `<name>.md`）。
  - `load_active`（只给 `active` 的）、`untrusted_project_resource_count`。
- `api.rs` + `app.rs` 新端点：
  - `GET /api/skills?cwd=`、`GET /api/prompt-templates?cwd=`（含 `cwd_trusted`）、
    `POST /api/skills`、`POST /api/prompt-templates`（`{name, content, scope: global|project, cwd?}`）、
    `DELETE /api/skills/{name}?scope=&cwd=`、`DELETE /api/prompt-templates/{name}?scope=&cwd=`。
  - `POST /api/sessions/{id}/attachments?name=&mime=`（原始字节体，10 MiB 上限，独立 `DefaultBodyLimit`）、
    `GET /api/sessions/{id}/attachments`。
  - `POST /api/sessions/{id}/messages` 支持 `attachments: [id]`：图片 → `[image: 名称, N bytes]` 占位文本 + `attachment.placeholder` 通知；
    文本类 → 截断 4000 字后以 `[附件: 名称（mime，bytes）]…``` 包裹嵌入正文；附件挂到消息上。
  - `GET /api/logs?tail=`（尾部日志，逐行再过 `scrub_secrets`）。
- `spawn_run`：按 `prompts.*_enabled` + 会话 cwd 调 `prompts::load_active` 注入 `spec.prompt_resources`；
  项目目录有 `.wind-chalk` 配置但未信任时写入 `spec.prompt_warnings`。
- `src/state.rs` / `api.rs`：会话视图的 `has_project_config` 改用 `trust::has_project_config`（含提示资源目录）。

### `wc-agent`

- `src/prompt.rs`：`PromptResource` 与 `render_prompt_resources`（技能带描述 + 正文截断 1500 字；模板只列 `/name：说明`；
  块头声明「提示资源、不是工具、不赋予执行权限、与用户要求冲突时以用户为准」）。
- `src/runner.rs`：`RunSpec.prompt_resources` / `prompt_warnings`；`execute()` 在边界声明之后注入提示资源块并发
  `system.notice{code:"prompt.resources", skills, templates}`；`prompt_warnings` 逐条发 `system.notice{code:"project_config_untrusted", level:"warn"}`。

### `wc-store`

- `src/attachments.rs`（新增，`attachments` 表在 `0001_init.sql` 已有）：`insert_attachment` / `get_attachment` /
  `list_attachments` / `attach_attachment_to_message`。字节由服务层写到 `data/files/<sha256>`（同哈希只存一份）。

### 二进制 `wind-chalk`

- `doctor.rs` 新增 `project_trust` 检查：扫描 `sessions.cwd` 去重，对存在 `.wind-chalk` 配置的目录检查信任；
  全部已信任 → PASS，存在未信任 → WARN 并列出目录与提示入口。

### 前端

- `views/settings.js` 新增「提示资源（skills / 提示模板）」卡片：列表（类型 / 来源 / 生效或未信任 / 删除）、
  新建（类型、名字、写到全局或项目、项目目录、内容）。
- `views/chat.js` 新增附件按钮：选择文件 → 发送时先上传再随消息发送（`api.uploadAttachment` / `postMessage(attachments)`）。
- `api.js`：`skills` / `templates` / `saveSkill` / `saveTemplate` / `deleteSkill` / `deleteTemplate` /
  `listAttachments` / `uploadAttachment` / `logs`。

## DoD 逐项对照（M6）

| DoD | 结果 | 证据 |
| --- | --- | --- |
| 项目级 skills 未信任不加载 | ✅ | `prompts::tests::global_resources_load_and_project_ones_need_trust`（未信任时 `active=false`，信任后生效并覆盖同名全局，改内容后信任自动失效）；`http::skills_and_templates_respect_the_trust_gate`（HTTP 层同样三条路径）；`runner::m6_prompt_resources_are_injected_and_untrusted_config_warns`（注入块 + `project_config_untrusted` 告警） |
| 图片附件在无视觉能力模型下被替为占位而非报错 | ✅（占位路径） | `http::attachments_upload_placeholder_in_message_and_logs_tail`：上传 PNG → 消息正文含 `[image: shot.png, 8 bytes]`，通道有 `attachment.placeholder` 通知，消息正常创建并开始运行 |
| `ask_question` 超时后模型收到「未回答」 | ✅（M4 第二轮已完成） | `runner::m4_ask_question_timeout_returns_unanswered_to_model` |
| `wind-chalk doctor` 能报出未信任项目配置与 DB 版本 | ✅ | `doctor::tests::untrusted_project_config_is_reported_until_trusted`（WARN → 信任后 PASS）；`database` 检查一直报告 schema 版本（`schema v2, 期望 v2`） |
| `node --check` 全部通过 | ✅ | `verify.ps1 -Quick` |

## 验证路径

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\verify.ps1 -Quick
cargo build --release
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\smoke.ps1
```

### 实测结果（2026-12-20）

- `verify.ps1 -Quick`：**全部通过**；测试总数 **451**（新增 11：wc-agent `prompt` 1 + `runner` 2、wc-server `trust` 2 + `prompts` 3 + `http` 2、binary `doctor` 1；另 wc-store attachments 无独立单测，经 HTTP 测试覆盖）。
- `smoke.ps1`：**65 项检查全部通过**（新增 8 项：skills 列表、模板保存/列出/删除、附件上传/列表/会话删除、`/api/logs`）。
- `cargo build --release` 成功。

## 关键实现决定

1. **信任摘要从「目录名列表」升级为「内容哈希」**：M4 的摘要把 skills / prompt-templates 只按目录名列表哈希，
   改文件内容不会让旧信任失效；M6 接入加载器时必须改掉，否则「改文件后自动失效」这条 DoD 不成立。改后旧的 trust.json 记录自然失效（摘要不同）。
2. **未信任的项目级资源不顶掉全局同名资源**：合并时只有 `trusted` 的项目级条目才覆盖全局；未信任的条目仍会在列表里以 `active=false` 展示，便于 UI 提示「去信任」。
3. **提示资源注入只有两类载体**：技能（描述 + 正文截断 1500 字）和模板（只列命令名）——模板正文不进 system prompt（与 wind-pi 的 `/name` 展开语义一致），
   注入块固定带「不是工具、不赋予执行权限」的声明。
4. **附件上传用「原始字节体 + query 里的 name/mime」**：避免为 `multipart/form-data` 引入 `multer` 依赖（缓存里没有），
   前端 `fetch(url, {body: file})` 即可；10 MiB 上限通过该路由单独的 `DefaultBodyLimit` 落实。
5. **图片统一占位**：`wc-llm::ChatMessage` 目前是纯文本 `content: String`，还没做多模态 parts；本次先落地 DoD 要求的
   「无视觉能力模型下替为占位而不是报错」路径，`caps.vision=true` 的真实图片输入留待后续（见下）。

## 第二批（同日）

### CLI-tool（§5.1）

- `wc-tools/src/cli_tool.rs`（新增）：`CliToolSpec`（`{name, command, args, description, risk, params, enabled}`，`args` 里 `{{参数名}}` 从模型参数取值）、
  `CliTool`（`impl Tool`，复用 `run_external_shell` 的超时/取消/输出上限/子进程树回收，风险档自声明并照常过风险上限与审批）；
  `validate_cli_tool_name`（不得与内置工具重名、保留 `mcp__` 前缀）、`parse_cli_tools`、`tools_from_specs`。
  为此把 `tools.rs` 的 shell 执行体提为 `pub run_external_shell`（shell 工具与 CLI-tool 共用）。
- `wc-server/src/cli_tools.rs`（新增）：`list` / `load_active` / `save` / `delete`（全局 `<home>/cli-tools.json` + 项目 `<cwd>/.wind-chalk/cli-tools.json`，
  项目级走信任门；同名时已信任的项目级覆盖全局）；同模块提供 `mcp_servers`（`mcp.json` 只做校验/展示，不启动 server）。
- `spawn_run`：构建 `ToolRegistry` 后注册 `cli_tools::load_active` 的工具。
- API：`GET/POST /api/cli-tools`、`DELETE /api/cli-tools/{name}?scope=&cwd=`、`GET /api/mcp-servers`（返回 `started: false` 与说明）、
  `GET /api/tools`（内置工具 + 生效 CLI-tool + `allow_risk`）。

### 通道检索与导出

- `wc-store/src/store_channel.rs`：`SqliteStore::search_channel(query, session_id?, limit)`（`payload_json`/`kind`/`actor` 的 LIKE，
  按 seq 倒序取最近 N 条再反转成正序）。
- API：`GET /api/channel/search?q=&session_id=&limit=`（缺 `q` → 400）。
- 导出（`m3.rs::export_session`）：新增 `attachments.json`（附件元数据），并把附件字节（总量预算 8 MiB，按 `attachments/<sha256>`）
  打进 zip；`manifest.counts` 增 `attachments` / `attachment_files`。

### 前端

- `views/channel_page.js`（`#/channel/:sessionId`）：独立通道页——通道/kind 筛选、全文搜索、当前列表导出 JSON。
- `views/replay.js`（`#/replay/:runId`）：运行回放视图（运行头部信息 + 逐条通道事件时间线 + 工具调用/证据计数）。
- `views/diagnostics.js`（`#/diagnostics`）：健康状态、工具与 CLI-tool、MCP 配置、日志尾部（已脱敏），带刷新。
- `views/chat.js`：页头新增「通道」「回放」链接（回放链接在拿到 run_id 后显示）；长会话只渲染最近 400 条并提示省略条数。
- `index.html` 导航新增「诊断」；`router.js` 新增 `#/channel/:id`、`#/replay/:id`、`#/diagnostics`；`api.js` 新增 `channelSearch` /
  `tools` / `cliTools` / `saveCliTool` / `deleteCliTool` / `mcpServers`。

### 第二批验证

- `verify.ps1 -Quick`：**全部通过**；测试总数 **461**（+10：wc-tools `cli_tool` 5、wc-store `search_channel` 1、wc-server `cli_tools` 3 + `http` 1）。
- `smoke.ps1`：**71 项检查全部通过**（+6：`/api/tools`、CLI-tool 保存/列出/删除、`/api/mcp-servers`、`/api/channel/search`）。
- `cargo build --release` 成功。

### 第二批新增已知偏差

1. **MCP stdio server 仍未启动**：`/api/mcp-servers` 只做配置解析与信任门校验（响应里带 `started: false` 与说明）；工具不会注册 `mcp__*`。
2. **CLI-tool 管理页未做**：后端 API 与工具注册已通，前端只在诊断页展示，没有单独的增删表单（可用 `POST /api/cli-tools` 或编辑 `cli-tools.json`）。
3. **附件与证据引用**：导出已包含附件，但 `evidence.kind = attachment` 未写。
4. **真实多模态 parts** 仍待做（`ChatMessage` 还是纯文本）。
5. 前端新增视图无自动化测试（`node --check` 通过，后端全链路有集成测试）。

## 第三批（同日）：MCP stdio 启动 + CLI-tool 前端管理表单

### MCP stdio 客户端（§5.1）

- `wc-tools/src/mcp.rs`（新增）：
  - `McpServerConfig`（`{name, command, args, env, risk, enabled}`）与 `parse_mcp_config`（接受 `{"servers":[…]}` 或数组；校验 server 名 `[A-Za-z0-9][A-Za-z0-9_-]{0,31}`）；
  - `McpClient`：JSON-RPC 2.0 over stdio（换行分隔）——`initialize` → `notifications/initialized` → `tools/list` → `tools/call`；
    非 JSON 行/通知跳过；`error` 转可读错误；进程退出（读到 EOF）报「关闭了输出」而不挂死；`Transport` 实现 `Drop` 会 `start_kill` 回收子进程；
    支持 `from_io`（测试用内存流）与 `connect`（真实子进程）。
  - `McpTool`（`impl Tool`）：工具名 `mcp__<server>__<tool>`，风险档取 server 配置（默认 `medium`），`tools/call` 结果取 `content[].text`，
    `isError=true` → `Failed(E_TOOL_ARGS)`；调用受 `ctx.timeout` / `ctx.cancel` 约束。
  - `connect_server_tools(config, timeout)`：连接 + 包装工具，失败返回错误文本（不 panic）。
  - 测试：4 个内存流测试（握手/列工具/调用/isError/服务端断流）+ 1 个真实子进程集成测试（用 `node -e` 写 10 行最小 MCP server，无 node 时自动跳过）。
- `wc-server/src/cli_tools.rs`：`mcp_servers` 改用 `parse_mcp_config`（条目增 `risk` / `enabled`）；新增 `connect_mcp_servers(paths, cwd, timeout)`：
  只启动 `active && enabled` 的 server（项目级走信任门）；失败的 server 变成 warning（不阻断运行）。
- `spawn_run` 异步任务：在 `execute` 之前拉取 MCP server、把 `mcp__*` 工具注册进本轮 `ToolRegistry`（克隆后追加），warning 并进 `spec.prompt_warnings`
  → 通道里以 `system.notice{code:"project_config_untrusted"}` 展示。
- `GET /api/mcp-servers?probe=true`：临时启动每个生效的 server、列出工具名（并回收进程）；返回 `probed` 与逐条的 `tools` / `probe_error`。
  默认（不 probe）只列配置，`started: false` + 说明文本。

### 前端 CLI-tool / MCP 管理（设置页）

- `views/settings.js` 新增「工具（CLI-tool / MCP server）」卡片：
  - 项目目录输入（看/写项目级配置用，可留空看全局）；
  - CLI-tool 列表（名称 / 来源·风险 / 生效或未信任 / 命令 argv 预览 / 删除）；
  - 新增表单：工具名、命令、参数（空格分隔，支持 `{{参数名}}`）、说明、风险档、写到全局或项目级 → `POST /api/cli-tools`；
  - MCP server 列表（名称 / 来源·风险 / 生效或未信任 / 命令）与「刷新列表」「探测启用中的 MCP server」按钮（`?probe=true`，展示每个 server 的工具名或探测失败原因）。
- `api.js`：`mcpServers(params)` 支持 `{cwd, probe}`。

### 第三批验证

- `verify.ps1 -Quick`：**全部通过**；测试总数 **468**（+7：wc-tools `mcp` 5、wc-server `cli_tools` 1（node 门控的真实 MCP 进程）+ `http` 1（probe 失败路径））。
- `smoke.ps1`：**72 项检查全部通过**（+1：`/api/mcp-servers?probe=true` 可达且 `probed=true`）。
- `cargo build --release` 成功。

### 第三批后仍未做

1. **真实多模态 parts**：`caps.vision=true` 的模型仍收到占位文本（`ChatMessage` 还是纯文本）。
2. **附件证据引用**：导出已包含附件；`evidence.kind=attachment` 未写。
3. **MCP 资源/提示类能力**：只做了 tools（`mcp__*`）；MCP 的 prompts/resources 不接。
4. **MCP server 生命周期**：目前按「每次运行启动一次、运行结束回收」；没有带连接池/重启退避的常驻模式。
5. **打磨项**：键盘可达性、加载态/空状态统一；前端新视图无自动化测试（后端全链路有集成测试，`node --check` 通过）。

## 本批未完成 / 已知偏差

1. **MCP 工具接入**：✅ 已补齐（stdio client + `mcp__<server>__<tool>` 注册 + `?probe=true` 探测）。
2. **CLI-tool 管理页**：✅ 已在设置页提供专用表单（列表/新增/删除 + MCP 列表与探测）。
3. **真实多模态输入**：`caps.vision=true` 的模型仍收到占位文本；需要把 `ChatMessage` 扩成 parts 并改三家协议的序列化。
4. **附件证据引用**：导出已包含附件；`evidence.kind=attachment` 未写。
5. **打磨项**：键盘可达性、加载态与空状态统一未做；长会话渲染上限已加（最近 400 条）；前端新视图无自动化测试。

## 下一步（建议顺序）

1. M7 发布：release profile 调优、`rust-embed` 内嵌 web、README/配置说明/API 文档、`0.0.0.0` setup/login 冒烟、许可检查；
2. 多模态 parts（`ChatMessage` 扩展 + 三家协议序列化）；
3. 打磨：键盘可达性、加载态/空状态、前端视图测试。
