# 配置说明

运行时配置的唯一事实源是 SQLite 的 `config_kv` 表，通过 `/api/settings`（或设置页「运行限制」区）读写；
`config.json` 只保留启动引导项。所有设置项都在 `wc-core::settings` 的注册表里（带默认值、类型、范围/枚举校验与说明），
`GET /api/settings` 会列出全部条目与当前值/来源（`default` / `db`）。

## 设置项注册表

### 上下文压缩（三管理器共用一个阈值）

| key | 类型 | 默认 | 说明 |
| --- | --- | --- | --- |
| `context.compaction.percent` | int | 80 | 触发阈值 = 模型窗口 × 百分比；plan / execution / eval 三个管理器各自套用自己的窗口 |
| `context.compaction.keep_recent_tokens` | int | 20000 | 压缩后保留的最近上下文 token 数 |
| `context.compaction.hard_trim_percent` | int | 95 | 硬裁剪兜底百分比（摘要仍超阈值时） |
| `context.compaction.chunk_tokens` | int | 24576 | 摘要分块大小 |

### 运行限制与预算

| key | 类型 | 默认 | 说明 |
| --- | --- | --- | --- |
| `limits.max_turns` | int | 40 | 运行轮次上限；耗尽 → `budget_exhausted` |
| `limits.budget_tokens` | int | 0（不限） | 会话 token 预算；耗尽 → `budget_exhausted`（重启后从 `usage_ledger` 恢复） |
| `limits.tool_timeout_seconds` | int | 120 | 单次工具调用墙钟上限 |
| `limits.run_timeout_minutes` | int | 60 | 运行级墙钟上限 |
| `limits.question_timeout_seconds` | int | 1800 | `ask_question` 超时（超时返回「用户未回答」） |
| `limits.run_timeout_minutes` | int | 60 | 运行级墙钟上限（0 = 不限）；到达后发 notice 并终态 `budget_exhausted` |
| `loop.repeat_threshold` | int | 3 | 同签名同结果连续重复多少次触发循环检测（0 = 关闭） |
| `loop.on_repeat` | enum | `notice` | 循环命中后的动作：`notice` / `pause` / `fail` |
| `escalation.enabled` | bool | true | 是否允许升级（false = 严格本地模式：失败就停） |
| `escalation.target` | enum | `pause` | `pause`（暂停等人工，不默默外发）/ `cloud_executor` |
| `escalation.tool_args_failures` | int | 3 | 工具参数连续解析失败多少次后升级（0 = 关闭） |
| `planning.enabled` | bool | true | 运行开始让 planner 角色做任务分解（未显式绑定 planner 时用当前激活模型兜底）；每个节点必须有 `acceptance` 验收定义，计划节点同步到任务白板 |
| `subagents.enabled` | bool | true | 子代理模式：父代理/用户可派生独立子会话并行执行（共享 cwd、任务白板、关键情报、记忆召回） |
| `subagents.auto` | bool | true | 计划 work 节点依赖满足时自动并发派发给子代理执行（受并发/深度上限约束） |
| `subagents.max_concurrent` | int | 3 | 单根会话同时运行的子代理并发上限（超出排队 queued） |
| `subagents.max_per_session` | int | 8 | 单根会话累计可派生子代理上限（含已结束） |
| `subagents.max_depth` | int | 1 | 子代理最大嵌套深度（1 = 父代理可派生、子代理不可再派生） |
| `subagents.timeout_seconds` | int | 600 | 单个子代理运行墙钟超时（秒） |
| `subagents.max_turns` | int | 20 | 单个子代理最大轮次上限（覆盖 `limits.max_turns`） |
| `notify.enabled` | bool | true | 启用通知渠道（运行完成/失败/取消、子代理结束、待审批、待回答时推送；需在「通知」页添加渠道） |
| `notify.timeout_seconds` | int | 5 | 单次通知请求超时（秒，1–60） |
| `llm.records.enabled` | bool | true | 记录每次模型请求/响应（已脱敏，可在「模型记录」页审计/排查） |
| `llm.records.max_rows` | int | 500 | 模型请求记录最多保留条数（10–100000，超过自动删最旧） |
| `llm.records.max_chars` | int | 200000 | 单条记录里 request/response 文本最大保留字符数（1000–5000000，超出截断） |
| `context.keep_recent_tool_results` | int | 6 | 发给模型时保留最近几条工具输出原文；更早的大输出折叠为占位符（0–50；原记录仍完整保存在库/证据里） |
| `context.fold_tool_result_min_chars` | int | 400 | 旧工具输出超过多少字符才折叠（0–100000） |
| `prompts.recall_max_chars` | int | 6000 | skills / prompt-templates 注入 system prompt 的总字符预算（500–100000） |
| `planning.max_nodes` | int | 8 | planner 单次计划的最大节点数（2–20；越小越省上下文） |
| `memory.rejected_ttl_days` | int | 30 | 拒绝过的记忆候选在多少天内不得被重新抽取为候选（0–365；0 = 不记住拒绝） |
| `tools.turbo` | bool | false | Turbo 模式：风险上限/审批规则触发的审批自动放行（`decided_by=turbo`；硬拒规则、强制审批策略与目标范围仍生效） |
| `tools.target_scope` | str(JSON) | `[]` | 目标范围限制：JSON 字符串数组，支持域名、`*.example.com`、IPv4 CIDR；空 = 不限制；只对能识别 URL/host 的参数生效 |
| `tools.target_scope_mode` | enum | `approval` | 命中范围外目标时：`approval` 挂起等人工审批（`rule_hit=target_scope:<host>`），`deny` 直接拒绝 |
| `executor.local_min_context_window` | int | 32000 | 本地 executor 有效工作窗口下限（小于它拒保存） |
| `judge.send_evidence_body` | bool | true | judge 是否附带证据正文（截断后进 judge prompt；关闭则只给证据 id） |

### 工具与安全

| key | 类型 | 默认 | 说明 |
| --- | --- | --- | --- |
| `tools.allow_risk` | enum | `medium` | 风险上限：`none` / `low` / `medium` / `high` / `critical`；高于上限的调用走审批 |
| `tools.disabled` | str(JSON) | `[]` | 被禁用的工具名列表（字符串数组）；对内置 / CLI-tool / MCP 工具都生效，`PATCH /api/tools/{name}` 会写这里 |
| `tools.approval_rules` | str(JSON) | `[]` | 审批规则数组：`{"id","rule":{"kind":"string|regex|argv_prefix",...},"reason"?}`；写入时会严格校验（JSON/正则/argv），运行时配置损坏会 fail-closed（宁可多问/多拒） |
| `tools.deny_rules` | str(JSON) | 含 `deny-rm-root` | 硬拒规则（同格式；命中直接拒，不进审批）；同样严格校验 + fail-closed |
| `tools.policies` | str(JSON) | `{}` | 逐工具策略：`{"工具名":{"approval":"inherit|require|allow","risk":"low|medium|high|critical"}}`；`require` 强制审批、`allow` 免审批（硬拒规则仍优先）、`risk` 覆盖工具自声明的风险档；写入时严格校验（`PATCH /api/tools/{name}` 写这里） |
| `tools.approval_timeout_seconds` | int | 600 | 审批超时；超时按拒绝 |
| `tools.digest_enabled` | bool | false | 大输出是否先由本地小模型压要点 |
| `tools.digest_over_bytes` | int | 8192 | 超过多少字节才做 digest |
| `tools.inline_output_bytes` | int | 51200 | 工具输出内联进 transcript 的字节上限（超出则截断，强制写证据并在结果里提示证据 id/回读地址） |

### 记忆与提示资源

| key | 类型 | 默认 | 说明 |
| --- | --- | --- | --- |
| `workspace.default_cwd` | str | `""` | 新建会话未指定 cwd 时的默认工作目录（绝对路径；空 = 用服务进程当前目录） |
| `memory.enabled` | bool | true | 记忆 L1–L3（召回注入 + 成功结束后用 memory 角色抽取） |
| `memory.recall_max_tokens` | int | 800 | 召回注入 token 预算（0 = 不注入；还会被压缩阈值 / 4 封顶） |
| `prompts.skills_enabled` | bool | true | 是否加载 skills（全局 + 已信任项目级） |
| `prompts.templates_enabled` | bool | true | 是否加载 prompt-templates |

## `config.json`（启动引导）

位于主目录（默认 `~/.wind-chalk/config.json`，UTF-8 无 BOM）：

```json
{
  "server": {
    "host": "127.0.0.1",
    "port": 8888,
    "allowed_hosts": ["127.0.0.1:8888", "192.168.1.10:8888"]
  },
  "auth": "auto",
  "home": null,
  "web_dir": null,
  "log_level": "info",
  "trusted_proxies": []
}
```

| 字段 | 说明 |
| --- | --- |
| `server.allowed_hosts` | `Host` 白名单（缺省只允许回环 Host）；非回环绑定必须配置 |
| `auth` | `auto`（默认：回环免登录，非回环要求登录）/ `required`（回环也要求登录） |
| `home` | 主目录覆盖（仅当 CLI 与 `WIND_CHALK_HOME` 都没给时生效，从默认 `~/.wind-chalk/config.json` 读） |
| `web_dir` | 静态资源目录（仅当 CLI 与 `WIND_CHALK_WEB_DIR` 都没给时生效；缺省用编译期内嵌前端） |
| `db_path` | SQLite 数据库文件路径（`--db` > `WIND_CHALK_DB` > `db_path` > `<home>/data/wind-chalk.db`；相对路径相对主目录）。可在「通用设置 → 数据库路径与迁移」选新位置并一键迁移（复制快照 + 写 `db_path`，重启生效） |
| `log_level` | `error|warn|info|debug|trace`（优先级：CLI > `WIND_CHALK_LOG_LEVEL` > `config.json` > `info`） |
| `trusted_proxies` | 非空时信任反代的 `X-Forwarded-Proto: https`，登录/setup 的会话 cookie 会加 `Secure`（默认不信任） |

配置优先级：命令行选项 > 环境变量 > `config.json` > 默认值。历史运行时键会被忽略并在启动时告警。

## 环境变量

| 变量 | 说明 |
| --- | --- |
| `WIND_CHALK_HOME` | 主目录（`--home` 覆盖） |
| `WIND_CHALK_HOST` / `WIND_CHALK_PORT` | 绑定地址/端口 |
| `WIND_CHALK_WEB_DIR` | 静态资源目录 |
| `WIND_CHALK_LOG_LEVEL` | 日志级别（`--log-level` 覆盖；默认 `info`，serve 实时输出到终端并写入 `<home>/logs/wind-chalk.log`；`wind-chalk logs --follow` 可在 CLI 滚动查看，Web 诊断页实时滚动显示） |
| `WIND_CHALK_DB` | SQLite 数据库文件路径（`--db` 覆盖；优先级低于 `--db`、高于 `config.json`） |
| `<PROFILE.api_key_env>` | 模型 profile 可声明从哪个环境变量读 API key |

## 项目级配置与信任门

`<cwd>/.wind-chalk/` 下可放：

| 文件/目录 | 作用 |
| --- | --- |
| `cli-tools.json` | 项目级 CLI-tool（数组，字段见 `docs/api.md` / `wc_tools::CliToolSpec`） |
| `custom-tools.json` + `scripts/` | 项目级自定义工具（HTTP / 脚本，字段见下文）与脚本文件 |
| `mcp.json` | 项目级 MCP server（`{"servers":[{"name","command","args","env","risk","enabled"}]}`） |
| `skills/<name>/SKILL.md` | 项目级技能（frontmatter 支持 `description:`） |
| `prompt-templates/<name>.md` | 项目级提示模板 |

这些都要求目录已信任（`PUT /api/trust {dir, approve:true}` 或界面「信任此目录」）。信任记录 = 规范化目录 +
`sha256(mcp.json, cli-tools.json, custom-tools.json, skills/**, prompt-templates/**, scripts/**)`：改任何一个文件内容，旧信任自动失效，
相关资源不加载并在通道/UI 提示（`system.notice{code:"project_config_untrusted"}`）。

全局配置在 `<home>/cli-tools.json`、`<home>/custom-tools.json`、`<home>/scripts/`、`<home>/mcp.json`、`<home>/skills/`、`<home>/prompt-templates/`，无需信任。

## CLI-tool / MCP 配置格式

`cli-tools.json`（数组）：

```json
[
  {
    "name": "git-status",
    "command": "git",
    "args": ["status", "--short"],
    "description": "查看工作区状态",
    "risk": "low",
    "params": { "type": "object", "properties": {} },
    "enabled": true
  }
]
```

`args` 里写 `{{参数名}}` 会从模型传入的工具参数里取值。工具名需满足 `[A-Za-z0-9][A-Za-z0-9_.-]{0,47}`，
不能与内置工具重名，也不能以 `mcp__` 开头。

`custom-tools.json`（数组，`kind` 区分 HTTP 与脚本）：

```json
[
  { "kind": "http", "name": "weather", "method": "GET",
    "url": "https://example.com/api?city={{city}}", "headers": { "X-From": "wind-chalk" },
    "body": null, "description": "查天气", "risk": "low",
    "params": { "type": "object", "properties": { "city": { "type": "string" } }, "required": ["city"] } },
  { "kind": "script", "name": "my-script", "runtime": "node", "file": "my-script.js",
    "description": "跑脚本", "risk": "medium",
    "params": { "type": "object", "properties": {} } }
]
```

HTTP 工具：`method` 支持 GET/POST/PUT/PATCH/DELETE/HEAD；URL / headers / body 里的 `{{字段}}` 替换为模型传入的
JSON 参数值（URL 做百分号编码）；`params.required` 缺字段直接报参数错误；非 2xx 响应视为失败。
脚本工具：`runtime` 支持 node / python / python3 / powershell / pwsh / bash / sh / cmd；脚本文件位于
`<home>/scripts/` 或 `<cwd>/.wind-chalk/scripts/`（界面保存时自动写入）；参数 JSON 通过环境变量
`WC_TOOL_ARGS`（另有 `WC_TOOL_NAME` / `WC_WORKDIR`）传入。两类工具风险档默认 `medium`，仍照常过风险上限与审批门，
也受 `tools.disabled` / `tools.policies` 控制；项目级需信任。

`mcp.json`：

```json
{
  "servers": [
    { "name": "fs", "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."], "risk": "medium" },
    { "name": "remote", "url": "https://example.com/mcp", "transport": "http",
      "headers": { "Authorization": "Bearer xxx" }, "risk": "medium" },
    { "name": "legacy-sse", "url": "https://example.com/sse", "transport": "sse" }
  ]
}
```

支持三种 transport：`stdio`（默认，配置了 `command`）、`http`（Streamable HTTP，配置 `url` 即默认）、
`sse`（旧版 HTTP+SSE）。`transport` 缺省时：只有 `command` → `stdio`；只有 `url` → `http`；两者同时给或都不给直接报错。
HTTP transport 用 POST JSON-RPC（响应可为 JSON 或 `text/event-stream`），自动记录并携带 `Mcp-Session-Id`；
SSE transport 先 GET 建立 SSE 流拿到 `endpoint`，再 POST JSON-RPC 到该地址。远程 server 支持自定义 `headers`
（列表只回显 header 名，不回显值）。

MCP 协议为 JSON-RPC 2.0（`initialize` → `notifications/initialized` → `tools/list` → `tools/call`）。
工具注册名为 `mcp__<server>__<tool>`；风险档取 server 的 `risk`（默认 `medium`），照常过风险上限与审批门。
每次运行连接一次（stdio 启动子进程 / 远程按需建连）、运行结束回收；连接失败只记 warning，不影响其它工具。

## 通知渠道

通知渠道存在数据库中，通过「通知」页或 `/api/notify/*` 管理；全局开关与超时由 `notify.enabled` /
`notify.timeout_seconds` 控制。支持类型：

- `webhook`：POST JSON `{event, title, text, ts, data}`；若配置了 `secret`，额外带请求头 `x-wc-secret`。
- `feishu`：POST `{"msg_type":"text","content":{"text":"..."}}`。
- `dingtalk`：POST `{"msgtype":"text","text":{"content":"..."}}`。

每个渠道可订阅事件（空数组 = 全部）：`run.completed` / `run.failed` / `run.cancelled` /
`subagent.finished` / `approval.pending` / `question.pending`；`test` 仅用于手工测试。每次投递结果
（成功/失败、HTTP 状态码、错误摘要）写入投递记录，保留最近 500 条。通知发送是异步入队，不阻塞运行。

## 模型请求记录（审计）

`llm.records.enabled` 为 true 时，每次模型调用（executor 流式调用以及 planner / judge / memory / compactor 等
`ModelRuntime` 角色，含子代理）都会记录：角色、profile、model、请求快照（messages/tools/采样参数）、
响应文本、工具调用、tokens、耗时、状态与错误，并关联 `session_id` / `run_id` / `subagent_id`。
写入前统一做密钥脱敏（`wc_core::redact::scrub_secrets`）与长度截断（`llm.records.max_chars`），
表内最多保留 `llm.records.max_rows` 条（自动删最旧）。可在「模型记录」页查看详情、按会话/运行/角色过滤与清空。

## Finding 验证 / 重测与 POE

关键情报（`board_findings`）增加验证字段：`verification_status`（`unverified` / `needs_retest` / `verified` /
`false_positive`）、`poe_level`（`poc` / `exploit` / `confirmed`）、`verification_note`、`evidence_ids`、
`verified_by/verified_at`、`retest_count/retest_task_id/last_retested_at`，并新增验证历史表 `finding_verifications`。
规则：标记 `verified` 需在本次请求中提供 `note` 或 `evidence_ids`；标记 `false_positive` 需填写原因（`note`）；
`POST /api/findings/{id}/retest` 会创建一条白板重测任务并把 finding 置为 `needs_retest`（累计次数）。
看板 finding 卡片可直接审核/设置 POE/发起重测/查看历史。

## 目标范围 / Turbo / 审批 decided_by

- `tools.target_scope`：JSON 数组，支持精确 host、`*.example.com`、IPv4 CIDR。Gate 在硬拒规则之后、会话授权与风险档之前
  检查能识别出的目标（参数里的 `url`/`host` 等字段，及 shell/自定义工具参数里的 `http(s)://` URL；文件/提示类工具不扫正文）；
  范围外目标：`approval` 模式挂起等人工审批（`rule_hit=target_scope:<hosts>`），`deny` 模式直接拒绝。
- 会话级覆盖：`/api/sessions/{id}/scope` 可覆盖全局范围（`GET`/`PUT`/`DELETE`）；无覆盖时继承全局设置。
- `tools.turbo`：自动放行风险上限/审批规则触发的审批（`approval.resolved` 与审计记为 `decided_by=turbo`），
  但硬拒规则、`target_scope` 与逐工具强制审批策略（`require`）仍生效。
- 审批决定写入 `approval_decisions` 审计表（`decided_by`: `human` / `turbo` / `rule` / `system` / `timeout`），
  可通过 `GET /api/approvals/history` 查看；安全设置变更会自动重建会话审批门（旧会话授权失效）。

## 上下文 / 记忆 / 规划优化（对标 wind-pi）

- **旧工具输出折叠**：发给模型前仅保留最近 `context.keep_recent_tool_results` 条工具输出原文，更早且超过
  `context.fold_tool_result_min_chars` 的输出折叠为占位符（库内记录与证据仍完整）；溢出压缩重试时会用折叠后的消息重建请求。
- **技能注入预算**：`prompts.recall_max_chars` 控制技能/模板注入总字符数：先列技能目录（名称+短描述），再在剩余预算内填充正文。
- **工具清单瘦身**：system prompt 只列工具名；CLI/HTTP/脚本/自定义工具清单不再重复描述与参数 schema（以工具定义为准），
  只保留路径/参数模板/用法。
- **记忆**：拒绝过的候选在 `memory.rejected_ttl_days` 天内不会被重新抽取为候选；召回按当前用户请求的关键词相关度
  在同层内优先排序（先保本会话 → 日 → 长期）。记忆抽取输出上限 1024 tokens（与 judge 评审一致）。
- **规划**：`planning.max_nodes` 控制最大节点数；planner 额外获得「记忆摘要 + 最近 4 条对话（截短 400 字/条）」背景，
  续聊/长会话不丢前置上下文也不塞整段历史；要求最终有 check 节点、避免重复已完成工作，输出上限降到 2048 tokens。
