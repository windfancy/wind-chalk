# 配置说明

运行时配置的唯一事实源是 SQLite 的 `config_kv` 表，通过 `/api/settings`（或设置页「运行限制」区）读写；
`config.json` 只保留启动引导项。所有设置项都在 `wc-core::settings` 的注册表里（带默认值、类型、范围/枚举校验与说明），
`GET /api/settings` 会列出全部条目与当前值/来源（`default` / `db`）。

## 设置项注册表

### 上下文压缩（三管理器共用一个阈值）

| key | 类型 | 默认 | 说明 |
| --- | --- | --- | --- |
| `context.compaction.percent` | int | 80 | 触发阈值 = 模型窗口 × 百分比；plan / execution / eval 三个管理器各自套用自己的窗口 |
| `context.compaction.keep_recent_tokens` | int | 6000 | 压缩后保留的最近上下文 token 数 |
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
| `planning.enabled` | bool | true | 运行开始让 planner 角色分解为纯 work 任务节点（未显式绑定 planner 时用当前激活模型兜底）；节点终态由执行结果直接决定，计划节点同步到任务白板 |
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
| `context.keep_recent_tool_results` | int | 2 | 上下文压缩发生时保留最近几条工具输出原文，其余大输出折叠（0–50；日常轮次不逐轮折叠以保证前缀缓存命中） |
| `context.fold_tool_result_min_chars` | int | 200 | 上下文压缩时旧工具输出超过多少字符才折叠（0–100000；日常轮次不改写历史） |
| `prompts.recall_max_chars` | int | 1200 | skills / prompt-templates 目录注入 system prompt 的总字符预算（技能正文由 `skill` 工具按需取回；500–100000） |
| `planning.max_nodes` | int | 8 | planner 单次计划的最大节点数（2–20；越小越省上下文） |
| `context.history_messages` | int | 60 | 每次运行从 DB 加载的历史消息条数上限（20–200） |
| `review.evidence_body_chars` | int | 4000 | approver 审核每条证据时拼进提示的正文采样字符预算（200–100000；超长取头 40%+中 20%+尾 40%） |
| `memory.digest_input_chars` | int | 24000 | digest 预消化输入文本最大字符数（输入先截断再交给 digest 模型） |
| `limits.tool_timeout_seconds` | int | 120 | 单次工具调用硬超时（秒，与取消令牌同时生效） |
| `memory.rejected_ttl_days` | int | 30 | 拒绝过的记忆候选在多少天内不得被重新抽取为候选（0–365；0 = 不记住拒绝） |
| `memory.recall_half_life_days` | int | 30 | 召回打分的时间衰减半衰期（天，1–365）：`memory.recall_half_life_days` 天前的记忆权重减半；越大越看重旧记忆 |
| `memory.recall_min_score` | int | 0 | 召回最低分（0–1000；0 = 不过滤）：打分低于此值的长期记忆不注入系统提示 |
| `memory.candidate_ttl_days` | int | 30 | 长期记忆候选超过多少天未审阅自动归档为 `rejected`（0 = 关闭；数据保留，`source_json.expired_reason=candidate_ttl`）；`wind-chalk gc` 与记忆列表会触发 |
| `tools.turbo` | bool | false | Turbo 模式：风险上限/审批规则触发的审批自动放行（`decided_by=turbo`；硬拒规则、强制审批策略与目标范围仍生效） |
| `tools.target_scope` | str(JSON) | `[]` | 目标范围限制：JSON 字符串数组，支持域名、`*.example.com`、IPv4 CIDR、URL（`https://example.com:8443/api`）、`host:port`、`host/path`、方法前缀（`GET,POST:`）；空 = 不限制；只对能识别 URL/host 的参数生效 |
| `tools.target_scope_mode` | enum | `approval` | 命中范围外目标时：`approval` 挂起等人工审批（`rule_hit=target_scope:<host>`），`deny` 直接拒绝 |
| `executor.local_min_context_window` | int | 32000 | 本地 executor 有效工作窗口下限（小于它拒保存） |
| `tools.rate_limit_per_minute` | int | 0 | 工具调用统一速率上限（次/分钟，0–60000；0 = 不限；令牌桶异步等待） |
| `tools.network_timeout_seconds` | int | 15 | 内置网络工具单次请求超时（秒，1–120） |
| `tools.max_response_bytes` | int | 1048576 | 内置 HTTP 工具单次响应体字节上限（1024–8388608） |
| `tools.evidence_max_chars` | int | 8000 | `evidence_get` 默认返回的最大字符数（可用 `limit` 分段读取） |
| `tools.network_proxy` | str | `""` | 内置网络工具出站代理（`http://host:port`；空 = 直连） |
| `tools.osint_sources` | str(JSON) | 见默认 | 被动情报数据源模板：`{"ct":"...{domain}...","rdap":"...{kind}/{target}...","dns_resolver":"1.1.1.1:53"}`，可在设置页修改 |

### 工具与安全

| key | 类型 | 默认 | 说明 |
| --- | --- | --- | --- |
| `tools.allow_risk` | enum | `medium` | 风险上限（决定「是否触发审批」）：`none` / `low` / `medium` / `high` / `critical`；高于上限的调用进入审批门，人工或 approver 模型批准后即可执行（审批结果是最终结果），硬拒与 `target_scope` deny 不可审批绕过 |
| `approvals.model_auto_enabled` | bool | `true` | 启用 approver 角色模型自动审批工具调用（需显式绑定 approver profile，且模型 `allow` 置信 ≥0.7） |
| `approvals.model_auto_max_risk` | enum | `high` | 允许模型自动审批的最高风险档（默认 `high`）；`target_scope` 与逐工具强制审批（`policy:*`）始终人工 |
| `approvals.model_auto_timeout_seconds` | int | 60 | 单次模型审批超时秒数，超时/低置信/模型拒绝回落人工挂起 |
| `approvals.model_auto_evidence` | bool | `true` | 允许复核页手动触发 approver 证据核验建议（仅写审计建议，不改验证状态） |
| `approvals.model_auto_finding` | bool | `true` | finding 创建后自动触发 approver 审核：缺省自动关联最近工具证据并附正文节选；置信 ≥0.8 时 `accept`→自动 `verified`（`verified_by=model`）、`reject`→保持 `unverified` 并写拒绝备注；低置信仅记建议 |
| `tools.disabled` | str(JSON) | `[]` | 被禁用的工具名列表（字符串数组）；对内置 / CLI-tool / MCP 工具都生效，`PATCH /api/tools/{name}` 会写这里 |
| `tools.approval_rules` | str(JSON) | `[]` | 审批规则数组：`{"id","rule":{"kind":"string|regex|argv_prefix",...},"reason"?}`；写入时会严格校验（JSON/正则/argv），运行时配置损坏会 fail-closed（宁可多问/多拒） |
| `tools.deny_rules` | str(JSON) | 含 `deny-rm-root` | 硬拒规则（同格式；命中直接拒，不进审批）；同样严格校验 + fail-closed |
| `tools.policies` | str(JSON) | `{}` | 逐工具策略：`{"工具名":{"approval":"inherit|require|allow","risk":"low|medium|high|critical"}}`；`require` 强制审批、`allow` 免审批（硬拒规则仍优先）、`risk` 覆盖工具自声明的风险档；写入时严格校验（`PATCH /api/tools/{name}` 写这里） |
| `tools.approval_timeout_seconds` | int | 600 | 审批超时；超时按拒绝 |
| `tools.digest_enabled` | bool | false | 大输出是否先由本地小模型压要点 |
| `tools.digest_over_bytes` | int | 8192 | 超过多少字节才做 digest |
| `tools.inline_output_bytes` | int | 16384 | 工具输出内联进 transcript 的字节上限（超出则截断，强制写证据并在结果里提示证据 id/回读地址） |

### 记忆与提示资源

| key | 类型 | 默认 | 说明 |
| --- | --- | --- | --- |
| `workspace.default_cwd` | str | `""` | 新建会话未指定 cwd 时的默认工作目录（绝对路径；空 = 用服务进程当前目录） |
| `memory.enabled` | bool | true | 记忆 L1–L3（`memory_search` 按需召回 + 成功结束后用 memory 角色抽取） |
| `memory.recall_max_tokens` | int | 400 | `memory_search` 单次召回 token 预算（0 = 不召回；还会被压缩阈值 / 4 封顶） |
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

每个渠道可订阅事件（空数组 = 全部）：`run.completed` / `run.failed` / `run.cancelled` / `run.paused` /
`run.budget_exhausted` / `subagent.finished` / `approval.pending` / `question.pending`；`test` 仅用于手工测试。
通知 URL 仅允许 http/https，默认拦截私网/环回/链路本地目标（`notify.allow_private_urls=true` 才允许本地推送）；
webhook secret 加密存储且 API 不回显（仅 `has_secret`），请求带 `x-wc-signature: sha256=<HMAC-SHA256(body)>` 签名头。
每次投递结果写入投递记录并裁剪保留最近 1000 条。通知发送是异步入队，不阻塞运行。

## 模型请求记录（审计）

`llm.records.enabled` 为 true 时，每次模型调用（executor 流式调用以及 planner / approver / memory / compactor 等
`ModelRuntime` 角色，含子代理）都会记录：角色、profile、model、请求快照（messages/tools/采样参数）、
响应文本、工具调用、tokens、耗时、状态与错误，并关联 `session_id` / `run_id` / `subagent_id`。
写入前统一做密钥脱敏（`wc_core::redact::scrub_secrets`）与长度截断（`llm.records.max_chars`），
表内最多保留 `llm.records.max_rows` 条（自动删最旧）。可在「模型记录」页查看详情、按会话/运行/角色过滤与清空。

## Finding 验证 / 重测与 POE（0.2.0 收口）

共享数据条目（`board_findings`，界面称「数据共享（只读看板）」）的审核字段独立存放于 `finding_reviews`
（迁移 `0009_finding_reviews`），验证/重测历史存于 `finding_verifications`：

- 字段：`verification_status`（`unverified` / `needs_retest` / `verified` / `false_positive`）、
  `poe_level`（`poc` / `exploit` / `confirmed`）、`verification_note`、`evidence_ids`（来自 `finding_evidence` 关联表）、`verified_by/verified_at`、
  `retest_count/retest_task_id/last_retested_at`。
- approver 自动审核只使用 finding 已绑定证据，输出 `{"conclusion":"supports|contradicts|insufficient","confidence":0..1,"evidence_refs":[...],"reason":"..."}`：仅 `supports` 且有效引用全部属于已绑定证据时自动 `verified`（`verified_by=approver`），其余写中文备注保持 `unverified`；模型工具 `finding_update` 禁止写 `verified`/`false_positive`；`retest_result` 写独立 `fix_status`（`unknown/open/fixed/not_applicable`），不改真实性核验状态。
- 状态迁移集中在 `wc-server/src/api/review.rs::plan_verification`（纯函数，带单元测试）：
  标记 `verified` 需在**本次请求**里提供 `note` 或 `evidence_ids`；标记 `false_positive` 需填写原因（`note`）；
  `needs_retest` / `unverified`（reopen）会清空 `verified_by/verified_at`；证据 id 自动 trim / 去重 / 单条 ≤200 字符 / 最多 50 个。
- `POST /api/findings/{id}/retest` 创建一条任务白板复核任务并把条目置为 `needs_retest`（累计次数）。
- 界面分工：**任务白板**（`#/tasks`）的任务列与「数据共享（只读看板）」只负责展示与写入共享数据；
  审核 / POE / 重测 / 历史在独立的**审批工作台**（`#/review`）。
- 导出归档（`POST /api/sessions/{id}/export`）新增 `reviews.json`：每条 = `board_findings` 字段 + 最新
  `finding_reviews` 字段（`manifest.json` 的 `counts.findings` / `counts.finding_reviews` 同步记录）。

## 配置导出 / 导入 / 预设 / 配置体检（0.2.0）

- **导出**（`GET /api/settings/export`）：只导 SQLite 里已修改的设置覆盖项（`{version, exported_at, settings}`），
  不含模型 profile、密钥、角色绑定。
- **导入**（`POST /api/settings/import`）：`{settings, mode: "merge"|"replace"}`；先全量校验（类型/范围/规则 JSON 严格校验），
  任一键非法则 400 且零改动；`replace` 会先清空全部设置覆盖再写入文件里的键。
- **恢复默认**（`POST /api/settings/reset`）：`{keys?: [..]}`，空/不传 = 全部覆盖项删除回默认；未知键 400。
- **预设**（`GET /api/settings/presets`、`POST /api/settings/presets/{id}/apply {dry_run?}`）：
  内置 `default` 与 `strict_security`；只改白名单键（见下），**不碰** `tools.approval_rules` / `tools.deny_rules` /
  `tools.target_scope` 本身 / 模型与角色绑定。`dry_run=true` 只返回 `changes[{key, from, to}]` 不写入。
  白名单：`tools.allow_risk`、`tools.turbo`、`tools.target_scope_mode`、`tools.approval_timeout_seconds`、
  `loop.repeat_threshold`、`loop.on_repeat`、`escalation.enabled`、`escalation.target`、`planning.enabled`、
  `memory.candidate_ttl_days`、`memory.recall_min_score`、`context.compaction.percent`。
- **配置体检**（`config_check::config_issues`）：检查审批/硬拒规则与 `tools.policies` / `tools.disabled` /
  `tools.target_scope` 是否损坏、`context.compaction.percent > hard_trim_percent`、角色绑定/降级链引用不存在或已停用
  profile、未绑定 `approver`、无可用 profile。结果同时出现在 `GET /api/health` 的 `config_issues`、诊断页与
  `wind-chalk doctor` 的 `config_issues` 检查项。

## 目标范围 / Turbo / 审批 decided_by

- `tools.target_scope`：JSON 数组，支持精确 host、`*.example.com`、IPv4 CIDR（可带 `:port`），以及 URL / `host:port` / `host/path` /
  `GET,POST:` 方法前缀（如 `https://example.com:8443/api/*`、`GET,POST:internal.test/admin`、`10.0.0.0/8:8080`）。
  Gate 在硬拒规则之后、会话授权与风险档之前检查能识别出的目标（参数里的 `url`/`host`/`method`/`port` 等字段，
  及 shell/自定义工具参数里的 `http(s)://` URL；文件/提示类工具不扫正文）；
  范围外目标：`approval` 模式挂起等人工审批（`rule_hit=target_scope:<hosts 或受约束端点>`），`deny` 模式直接拒绝。
- 会话级覆盖：`/api/sessions/{id}/scope` 可覆盖全局范围（`GET`/`PUT`/`DELETE`）；无覆盖时继承全局设置。
- `tools.turbo`：自动放行风险上限/审批规则触发的审批（`approval.resolved` 与审计记为 `decided_by=turbo`），
  但硬拒规则、`target_scope` 与逐工具强制审批策略（`require`）仍生效。
- 审批决定写入 `approval_decisions` 审计表（`decided_by`: `human` / `turbo` / `rule` / `system` / `timeout`），
  可通过 `GET /api/approvals/history` 查看；安全设置变更会自动重建会话审批门（旧会话授权失效）。

## 上下文 / 记忆 / 规划优化（对标 wind-pi）

- **旧工具输出折叠（仅在压缩边界执行）**：日常请求直接发送 `messages` 原文，不做逐轮滑动折叠——逐轮把「倒数第 3 条工具输出」
  从原文改写成占位符会让前缀每轮漂移，上游前缀缓存命中率跌到约 80% 以下。现在只在上下文压缩达到阈值（或手动压缩）时，
  按 `context.keep_recent_tool_results` / `context.fold_tool_result_min_chars` 一次性折叠（库内记录与证据仍完整），
  其余轮次前缀逐字节稳定。跨 run 系统提示、冷启动（system + 工具 schema 首请求）与压缩边界仍会产生合理的新 prefill。
- **工具 schema 懒加载**：仅常驻基础工具 + `tool_list`/`tool_call` 元工具；71 个安全工具与 CLI/MCP/自定义工具按需发现与调用，
  经同一风险门、审批与审计；system prompt 只列常驻工具名。
- **技能按需取回**：`prompts.recall_max_chars` 控制技能/模板目录注入预算（仅名称+短描述）；正文由 `skill` 工具按名称取回。
- **工具输出截断**：单次输出上限 1200 行 / 16 KiB（`tools.inline_output_bytes`），超限原文强制落证据库，可按证据 id 回读。
- **记忆**：拒绝过的候选在 `memory.rejected_ttl_days` 天内不会被重新抽取为候选；召回打分（`rank_for_recall`，
  纯 Rust 内存打分，不引 FTS5/embedding）= 正文关键词命中 ×100 + 实体/别名命中 ×200 + 时间衰减（按
  `memory.recall_half_life_days` 半衰期算 0–99）+ kind 权重 0–6；`memory.recall_min_score` 过滤低分项；L1/L2
  仍保底靠前。每次注入写一条 `memory_recalls` 记录（候选数 / 注入条数 / 消耗 tokens，可在记忆页「最近召回」查看）。
  超过 `memory.candidate_ttl_days` 的长期候选自动归档（`rejected`，`source_json.expired_reason=candidate_ttl`）。
  记忆抽取输出上限 1024 tokens（与 approver 评审一致）。
- **规划**：`planning.max_nodes` 控制最大节点数；planner 额外获得「记忆摘要 + 最近 4 条对话（截短 400 字/条）」背景，
  续聊/长会话不丢前置上下文也不塞整段历史；只输出纯 work 节点，避免重复已完成工作，输出上限 2048 tokens。
  **攻击意图与资产锚定**：规划前服务端提供 `plan_context`（当前授权范围 + 按 `TargetScope` 过滤后的资产与事实 +
  未覆盖资产 + 既有发现 + 覆盖度）；planner 为安全测试节点输出 `intent`（hypothesis / vuln_class / verify_method /
  evidence_required / severity）与 `asset_ids`。`asset_ids` 只能引用资产清单里的 id，编造或范围外 id 会校验失败并触发修复重写；
  计划落库时保存节点 `intent_json` / `asset_ids_json`。节点指令与计划面板展示攻击意图与锚定资产，
  执行器 system prompt 附带 `[资产清单]` 图例（id → kind/value）。
  **执行与终态（0.4.0 净切）**：planner 只产出 work 节点；节点终态按执行结果直接判定 `done`/`failed`，
  依赖失败/跳过的下游自动 `skipped` 并继续传播；全部终态后发布 `execution.summary` 并落计划终态（有失败则 run `failed`）。
  预算耗尽/超时把未执行节点标 `skipped` 而非 `failed`。不再有评估节点、goal 级评估、自动重规划或手动修订链。
  **探索图**：节点终态自动写入一条探索事实（成功 `fact` / 失败也写 `fact` 并标注结果，不写 `negative`；带节点键、资产锚定与证据引用；
  `source` = `executor`/`verifier`/`approver` 等）。模型可用 `record_fact` 追加已确认/已否定情报，
  `finding_record` 同步写入 `kind=finding` 事实与锚点；血缘写 `node --yields--> fact` / `node --proves--> finding` /
  `fact|finding --covers--> asset`，锚点表 `exploration_anchors` 支撑覆盖度（`coverage_report` / `plan_context` / 计划页覆盖视图）。
  关键情报共享：planner 背景含探索事实与子代理摘要；执行器 system prompt 追加 `[关键情报]`；节点指令注入与锚定资产相关的
  事实（含已否定方向）；`task_board_list` 同时返回事实列表；`graph_overview` / `node_detail` / `list_untested_assets` 供模型检索。
