# API 参考

所有接口返回统一信封：成功时是资源 JSON；失败时是

```json
{ "error": { "code": "E_xxx", "message": "…", "field": "可选字段名", "details": { }, "error_id": "内部错误时才给" } }
```

浏览器写入路径需要同源（`Origin` 校验）+ `X-WC-CSRF`（先 `GET /api/auth/me` 取 `csrfToken`）。
脚本可用 `Authorization: Bearer <api-token>`（`wind-chalk token new` 生成），免 CSRF。

## 鉴权

| 方法与路径 | 说明 |
| --- | --- |
| `GET /api/auth/me` | 当前身份：`{user, authenticated, via, auth, auth_required, needs_setup, csrfToken, loopback}` |
| `POST /api/setup` | 首次创建管理员（仅需登录模式且无账户）：`{username, password, setup_token}`；需 `keys/setup-token.txt` 里的一次性令牌 |
| `POST /api/auth/login` | 口令登录：`{username, password}` → 200 + `Set-Cookie: wc_session=…; HttpOnly; SameSite=Strict`（5 次/5 分钟失败限速，429 带 `Retry-After`） |
| `POST /api/auth/logout` | 删会话 + 清 cookie |
| `POST /api/auth/password` | 改口令（需会话 cookie）：`{current_password, new_password}`；成功后其它会话失效并换新 cookie |

回环绑定且 `auth=auto` 时免登录（`POST /api/setup` 返回 403）。需登录模式下，除 `/api/health`、`/api/version`、
`/api/auth/me`、`/api/auth/login`、`/api/setup` 与 GET 静态资源外，未登录请求一律 401 `E_UNAUTHORIZED`。

## 基础

| 方法与路径 | 说明 |
| --- | --- |
| `GET /api/health` | 健康状态：DB/密钥/主目录/服务信息 + `paths`（home / db_file / web_dir / evidence_dir / files_dir / exports_dir / logs_dir）+ `config_issues`（配置体检问题 `[{level, key, message}]`，空 = 健康） |
| `GET /api/version` | 名称、版本、schema 版本 |
| `GET /api/logs?tail=200` | 日志尾部（已脱敏） |

## 会话与运行

| 方法与路径 | 说明 |
| --- | --- |
| `GET /api/sessions?limit=` | 会话列表（含 `running` / `cwd_trusted` / `has_project_config`） |
| `POST /api/sessions` | 建会话：`{title?, cwd?, workspace_id?, asset_group_ids?}`；`workspace_id` 绑定已登记工作空间（cwd 必须等于工作空间根目录），`asset_group_ids` 初始绑定资产组（授权组内资产；组不存在 400） |
| `GET /api/sessions/{id}` | 会话详情（含 `spent_tokens` / `budget_tokens`） |
| `PATCH /api/sessions/{id}` | 重命名 / 改工作目录：`{title?, cwd?}`（`cwd` 空串清空→默认；不存在目录 → 400） |
| `DELETE /api/sessions/{id}` | 删会话（取消运行、清挂起审批/提问、丢会话审批门） |
| `GET /api/sessions/{id}/messages?limit=` | 消息列表（含运行结束落库的 `content.kind="run_report"` 完成报告卡片） |
| `POST /api/sessions/{id}/report` | 历史会话补生成完成报告（确定性汇总已落库事实/任务/证据，不额外调用 LLM），落库 assistant 消息并发布 `system.report` |
| `POST /api/sessions/{id}/messages` | 发消息并启动运行：`{content, attachments?: [id]}`（有附件时 `content` 可为空）；运行中返回 409 `E_ACTIVE_RUN` |
| `POST /api/sessions/{id}/cancel` | 取消活动运行 |
| `POST /api/sessions/{id}/steer` / `followup` | 插话 / 排队跟进：`{content}` |
| `POST /api/sessions/{id}/resume` | 从最近检查点恢复：`{goal?}` |
| `GET /api/sessions/{id}/channel?channel=&kind=&task_id=&corr_id=&after=&limit=` | 通道消息查询 |
| `GET /api/sessions/{id}/events` | SSE：通道事件（`id` = seq，支持 `Last-Event-ID`）+ 流式增量 |
| `GET /api/channel/search?q=&session_id=&limit=` | 通道消息 LIKE 检索（payload/kind/actor） |
| `GET /api/runs/{id}` | 运行详情 |
| `GET /api/runs/{id}/replay` | 运行回放：`{run, channel, tool_calls, evidence_ids}` |
| `GET /api/sessions/{id}/roles` | 会话级角色覆盖列表（`{overrides: [{role, profile}]}`） |
| `PUT /api/sessions/{id}/roles` | 设置/清除会话级角色覆盖：`{bindings: [{role, profile: "名字"|null}]}`（`null` 清除，回退全局绑定；未知角色/不存在或停用的 profile → 400） |
| `POST /api/sessions/{id}/compact` | 手动触发一次上下文压缩（调试）；未绑定 compactor 角色 → 400（`field=role`）；结果写入 `context_compactions` 并记用量 |

## 模型与角色

| 方法与路径 | 说明 |
| --- | --- |
| `GET/POST /api/model-profiles` | 模型 profile 列表 / 新增（密钥只写不读；支持 `thinking?: low|medium|high` 思考链强度）；列表返回 `active`（默认）与 `active_names`（多模型同时激活） |
| `POST/DELETE /api/model-profiles/{id}/activate` | 激活（加入激活集合，可多个；最新激活的为默认）/ 取消激活单个 |
| `PATCH/DELETE /api/model-profiles/{id}` | 修改 / 删除 |
| `POST /api/model-profiles/{id}/test` | 连通性测试 |
| `POST /api/model-profiles/{id}/activate` | 激活为默认 executor profile |
| `GET/PUT /api/roles` | 角色绑定与降级链 |
| `GET/PUT /api/settings` | 设置注册表列表 / 批量写入：`{patch: {key: value}}`；`tools.approval_rules` / `tools.deny_rules` / `tools.disabled` / `tools.target_scope` 写入前严格校验（坏 JSON/正则/argv/CIDR → 400） |
| `GET /api/settings/export` | 导出已修改的设置覆盖项：`{version, exported_at, settings}`（不含 profile / 密钥 / 角色绑定） |
| `POST /api/settings/import` | `{settings, mode: "merge"|"replace"}`：全量校验通过才写入，任一键非法 → 400 且零改动；`replace` 先清空全部覆盖 |
| `POST /api/settings/reset` | `{keys?: [..]}`：恢复指定键为默认（不传/空数组 = 全部覆盖项删除）；未知键 → 400 |
| `GET /api/settings/presets` | 内置预设列表 `{presets: [{id, name, description, settings}], keys}`（`default` / `strict_security`，只含白名单键） |
| `POST /api/settings/presets/{id}/apply` | `{dry_run?}`：应用预设，返回 `{preset, dry_run, changes: [{key, from, to}], applied}`；`dry_run=true` 只预览不写入；未知预设 → 404 |
| `GET /api/usage?session_id=&run_id=` | 用量台账汇总 |
| `GET /api/catalog/models` | 内置模型目录（窗口/能力/价格，`catalog_version`、`default_context_window`） |

## 审批 / 问答 / 记忆

| 方法与路径 | 说明 |
| --- | --- |
| `GET /api/approvals?session_id=` | 挂起审批列表（完整 args、`args_hash`、`scope_key`、`risk`、`rule_hit`） |
| `POST /api/approvals/{id}/decide` | `{decision: allow_once|allow_session|deny, args_hash}`；`args_hash` 不一致 → 409 `E_APPROVAL_STALE` 并按拒绝处理 |
| `GET /api/questions?session_id=` | 挂起提问列表 |
| `POST /api/questions/{id}/answer` | `{answer}`（空回答 400） |
| `GET /api/memory?scope=&status=&session_id=&day=&kind=&q=&limit=` | 记忆列表 / 搜索 |
| `POST /api/memory` | 写一条记忆：`{text, scope?: session|daily|long_term, kind?, entity?, aliases?, relation?}`；跨库同句 409 并提示用 move |
| `PATCH /api/memory/{id}` | 编辑（长期条目转回 `candidate`） |
| `DELETE /api/memory/{id}` | 删除 |
| `POST /api/memory/{id}/accept` / `reject` | 审阅长期候选（`accept` 前检查跨库重复） |
| `POST /api/memory/{id}/move` | 换库：`{scope, session_id?, day?}`；撞上目标库同一条 409 |
| `POST /api/memory/relate` | 写关系：`{subject, predicate, object, text?, aliases?}` |
| `GET /api/memory/graph` | 实体关系图：`{nodes, edges}` |
| `POST /api/memory/bulk` | `{ids: [..], action: "accept"|"reject"|"delete"}`：批量审阅 / 删除（≤200 条），逐条结果 `{action, applied, failed, results: [{id, ok, error?}]}`，不整体失败 |
| `GET /api/memory/recalls?session_id=&limit=` | 最近记忆召回记录（新的在前）：`{recalls: [{id, session_id, run_id, query, injected_ids, candidates_count, injected_count, block_tokens, created_at}]}` |
| — | `GET /api/memory` 读取前会按 `memory.candidate_ttl_days` 把过期候选归档为 `rejected`（标 `expired_reason=candidate_ttl`） |

## 信任 / 工具 / 提示资源

| 方法与路径 | 说明 |
| --- | --- |
| `GET /api/trust` | 信任记录列表 |
| `PUT /api/trust` | `{dir, approve}`；批准时记录内容摘要，改文件后自动失效 |
| `GET /api/tools?cwd=` | 内置工具 + CLI-tool + 自定义工具（`custom_tools`：HTTP / 脚本，含 `enabled`/`approval`/`policy_risk`/`effective_risk`/`registered`）+ `disabled` / `policies` / `allow_risk` |
| `PATCH /api/tools/{name}` | 工具卡片策略：`{enabled?, approval?: inherit|require|allow, risk?: low|medium|high|critical|null}`（写 `tools.disabled` / `tools.policies`） |
| `GET /api/fs/list?path=` | 列出本地目录（供「选择工具路径」弹窗；不传 `path` 列主目录；不存在目录 → 400） |
| `POST /api/cli-tools/probe` | `{command, args?}`：跑 `<command> --help`/`-h`（兼容输出后不退出进程、clap/Go flag 格式、子命令型工具）：返回 `name/description/risk/flags/help_preview`、**`args_template`**（如 `dir --wordlist {{wordlist}} --url {{url}}`）、**`params`** JSON schema、`subcommands`（已探测子命令各自的模板与 schema）、`available_subcommands`（全部子命令，供前端按需探测）；传 `args: [子命令]` 时直接探测该子命令 |
| `POST /api/fs/pick` | `{kind: dir|file|save, title?, default_name?}`：在服务端弹出操作系统原生对话框选路径；返回 `{path, cancelled}`（无桌面环境时 400，前端回退页内浏览） |
| `POST /api/db/migrate` | `{path}`：把当前 SQLite 快照复制到新路径（`VACUUM INTO`，不覆盖已存在文件）+ 写入 `config.json` 的 `db_path`；返回 `{path, bytes, config_updated, restart_required}`（重启后生效） |
| `GET /api/sessions/{id}/board` | 任务白板 + 多智能体监测：`{tasks, findings, facts, assets, coverage, subagents, agents, tools, run, stats}`（`tools` 为执行器可见的已启用工具列表，CLI 工具附 `command/args/params`；`findings.kind` 自动包含 `result_summary`、`document`、`execution_error`、`verification`、`problem`，另有手工/智能体共享的 `insight/risk/decision/fact`；0.3.3 起 `facts` 为探索事实、`assets` 供表单点选锚定、`coverage` 为覆盖摘要；0.3.5 起 `assets` 仅含**会话授权资产**（绑定资产组并集 ∪ 本会话发现），`coverage` 按授权资产统计） |
| `POST /api/sessions/{id}/subagents` | 人工派生子代理：`{title, instruction, task_id?, acceptance?, role?, max_turns?}` → `{subagent}`（独立子会话 + 独立运行，共享 cwd/白板/情报；受 `subagents.max_depth/max_per_session` 约束；`acceptance` 为完成标准说明） |
| `GET /api/subagents/{id}` | 子代理详情：`{subagent, findings, messages}`（关联情报 + 子会话最近消息） |
| `POST /api/subagents/{id}/steer` | `{message}`：向运行中子代理发送纠偏指令（写入子会话 steer 队列） |
| `POST /api/subagents/{id}/cancel` | 取消子代理（排队中直接取消；运行中发 cancel 令牌） |
| `GET /api/sessions/{id}/subagents/traces?q=&limit=` | 跨子代理检索执行过程（消息/内容关键字） |
| `POST /api/sessions/{id}/tasks` | `{title, description?, acceptance?, owner?, priority?}`：人工添加白板任务（`pending`；`acceptance` 为完成标准说明） |
| `PATCH /api/tasks/{id}` | 任务下发 / 状态更新：`{title?, description?, acceptance?, status?, owner?, result_summary?, review_note?}`（状态含 `pending/dispatched/in_progress/done/failed/skipped`；`done` 仅表示执行完成，不等同漏洞审核通过） |
| `DELETE /api/tasks/{id}` | 删除白板任务 |
| `POST /api/sessions/{id}/findings` | `{kind?, content, task_id?, asset_ids?: [string], evidence_ids?: [string]}`：共享一条关键情报；`asset_ids` 需为本会话授权资产（绑定资产组的并集 ∪ 本会话发现的资产；未授权 400），写入探索图 finding 事实与锚点（响应带 `fact_id`）；开启 `approvals.model_auto_finding` 且已显式绑定 approver 时，后台自动审核（未传证据则自动关联最近工具证据），规则同 `model-review` |
| `GET /api/cli-tools?cwd=` | CLI-tool 列表（全局 + 项目级，含 `active/trusted/source`） |
| `POST /api/cli-tools` | `{name, command, args, description?, risk?, params?, scope?: global|project, cwd?}` |
| `DELETE /api/cli-tools/{name}?scope=&cwd=` | 删除 |
| `GET /api/mcp-servers?cwd=&probe=` | MCP server 列表（`transport: stdio|http|sse`、`url`、`header_names`）；`probe=true` 临时连接（stdio 进程 / 远程 HTTP·SSE）并列出工具名 |
| `GET /api/custom-tools?cwd=&session_id=` | 自定义工具（HTTP / 脚本）列表（全局 + 项目级，含 `active/trusted/source/code/script_missing`） |
| `POST /api/custom-tools` | `{name, kind: http|script, scope?: global|project, cwd?, description?, risk?, params?, enabled?, timeout_seconds?, method?, url?, headers?, body?, runtime?, code?}`；脚本代码写入 `scripts/<name>.<ext>` |
| `DELETE /api/custom-tools/{name}?scope=&cwd=` | 删除自定义工具（连带清理脚本文件） |
| `GET /api/notify/channels` | 通知渠道列表 + 可订阅事件目录（`events`：run.completed / run.failed / run.cancelled / subagent.finished / approval.pending / question.pending；空数组 = 全部） |
| `POST /api/notify/channels` | `{name, kind: webhook|feishu|dingtalk, url, secret?, events?, enabled?}` |
| `PATCH /api/notify/channels/{id}` / `DELETE /api/notify/channels/{id}` | 更新（名称/类型/URL/密钥/事件/启用）/ 删除 |
| `POST /api/notify/channels/{id}/test` | 发一条测试通知 → `{ok, status_code, error}`（计入投递记录） |
| `GET /api/notify/deliveries?limit=` | 最近投递记录（channel / event / ok / status_code / error） |
| `GET /api/llm-records?session_id=&run_id=&role=&limit=` | 模型请求记录摘要列表（不含完整请求体；角色如 executor/planner/approver/memory） |
| `GET /api/llm-records/{id}` | 单条完整记录：请求快照（messages/tools/参数）、响应文本、工具调用、tokens、耗时、状态 |
| `DELETE /api/llm-records?session_id=` | 清空模型记录（带 `session_id` 只清该会话，否则全部） |
| `PATCH /api/findings/{id}/verification` | `{status?: unverified|needs_retest|verified|false_positive, poe_level?: poc|exploit|confirmed, note?, evidence_ids?: [string], actor?}`：设置验证状态 / POE / 备注 / 证据；`verified` 需本次提供 note 或 evidence_ids，`false_positive` 需提供 note；写一条验证历史 |
| `POST /api/findings/{id}/retest` | `{instruction?}`：创建一条复核任务并把 finding 置为 `needs_retest`（`retest_count+1`、记录 `retest_task_id`），写验证历史 |
| `GET /api/findings/{id}/verifications` | finding 的验证/重测历史（action / from→to / poe_level / note / evidence_ids / actor / task_id） |
| `POST /api/findings/{id}/model-review` | 立即让 approver 审核 finding（只使用 finding 已绑定证据，不兜底抓证据；写 `approval_decisions`，details 带 `finding_id`/`conclusion`/`effective`/`confidence`）；响应 `{finding_id, assessment, review, applied, min_confidence}`；仅处理 `unverified`/`needs_retest`：`supports` 且 `evidence_refs` 全部有效 → `verified`（`verified_by=approver`）；`contradicts`/`insufficient` 写中文备注保持 `unverified`（`applied` 表示是否写入状态/备注） |
| `GET /api/approvals/history?session_id=&limit=` | 审批决定审计（decision / decided_by: human·turbo·rule·system·timeout / rule_hit / reason） |
| `GET/PUT/DELETE /api/sessions/{id}/scope` | 会话级目标范围覆盖（`{targets?: [host|*.domain|IPv4 CIDR|URL|host:port|host/path|METHODS:...]}`；GET 返回 `targets/inherited/global_targets/effective_targets/mode`；DELETE 恢复继承全局 `tools.target_scope`） |
| `GET/POST /api/skills`、`GET/POST /api/prompt-templates` | 提示资源列表 / 写入：`{name, content, scope?, cwd?}` |
| `DELETE /api/skills/{name}?scope=&cwd=`、`DELETE /api/prompt-templates/{name}?scope=&cwd=` | 删除 |
| `GET /api/sessions/{id}/attachments` | 附件列表 |
| `POST /api/sessions/{id}/attachments?name=&mime=` | 上传附件（原始字节体，≤10 MiB，mime 白名单：图片 / 文本 / JSON / PDF） |
| `GET /api/attachments/{id}/raw` | 附件原件（带 mime 与 inline 文件名）；发消息携带附件后会以 `kind=attachment` 进证据库 |

## 计划 / 证据 / 导出

| 方法与路径 | 说明 |
| --- | --- |
| `GET /api/sessions/{id}/plan` | 最新计划（`plan`：objective/status/revision + 节点执行状态/起止时间/attempts/intent_json/asset_ids）+ 压缩记录 `compactions`（0.4.0 净切后不再返回 evaluations/revisions） |
| `GET /api/sessions/{id}/exploration` | 探索图视图：`facts`（fact/negative/finding）、`edges`（yields/proves/covers）、`anchors`（node/fact/finding→asset）、`findings`、`subagents` 摘要、`coverage`（按**会话授权资产**统计：`covered`/`anchored`/`tested_by`/`facts_count`/`negative_count`/`findings_count`/`traffic`/`evidence` 与未覆盖列表） |
| `GET /api/assets?kind=&q=` | **全局资产库**（0.3.5 起与会话剥离）：`{count, assets, groups}`；每条带 `groups`（所属资产组）与 `asset_facts`；`groups` 含成员 `asset_ids` 与 `asset_count` |
| `GET /api/asset-graph?group_ids=` | 全局资产—事实—跨会话节点/证据关系图数据（逗号分隔资产组 id 过滤，空 = 全库）：`{assets, asset_facts, anchors, facts, edges, groups, sessions}` |
| `POST /api/assets` | `{kind, value, label?, attributes_json?, evidence_id?}`：登记全局资产（无会话归属；`kind` ∈ domain/subdomain/ip/service/endpoint/app；全库按 `(kind,value)` 去重；`ip` 值支持 IPv4 或 CIDR 网段（如 `192.168.1.0/24`，/32 规范化为单地址）；单 IP 与网段各自独立行；endpoint 只小写 scheme/host，path/query 大小写原样保留） |
| `PATCH /api/assets/{id}` | `{label?, attributes_json?}`：改展示名 / 属性（`kind` 与 `value` 不可变，避免破坏锚点与去重键） |
| `DELETE /api/assets/{id}` | 删除全局资产并级联清理 `asset_facts`、资产组成员、会话发现授权、全部会话的探索图锚点与边、探索事实与计划节点里的 `asset_ids` 引用 |
| `POST /api/assets/{id}/facts` | `{fact_type, value, evidence_id?}`：追加资产事实 |
| `DELETE /api/assets/{id}/facts/{fact_id}` | 删除一条资产事实 |
| `GET /api/asset-groups` | 资产组列表（0.3.5）：`{count, groups:[{id,name,description,asset_ids,asset_count,created_at,updated_at}]}` |
| `POST /api/asset-groups` | `{name, description?}`：新建资产组（名称唯一，201） |
| `PATCH /api/asset-groups/{id}` | `{name?, description?}`：改名 / 改说明（重名 400） |
| `DELETE /api/asset-groups/{id}` | 删除资产组（同步清理成员与会话绑定） |
| `PUT /api/asset-groups/{id}/members` | `{asset_ids: [string]}`：全量替换组成员（资产不存在 400） |
| `GET /api/sessions/{id}/asset-groups` | 会话绑定的资产组：`{session_id, group_ids, groups, authorized_assets_count}`（授权资产 = 绑定组并集 ∪ 本会话新发现资产） |
| `PUT /api/sessions/{id}/asset-groups` | `{group_ids: [string]}`：全量替换会话绑定的资产组（授权来源；组不存在 400） |
| `GET /api/sessions/{id}/evidence` | 证据列表 |
| `GET /api/evidence/{id}/raw` | 证据原始内容 |
| `GET /api/sessions/{id}/compactions` | 压缩记录 |
| `POST /api/sessions/{id}/export` | 导出 zip（manifest / transcript.md / messages.json / plan.json / channel.jsonl / attachments.json / reviews.json（finding 审核状态与验证记录）+ 小体积附件） |
| `GET /api/exports/{name}` | 下载 `data/exports/` 下的导出包 |

## SSE 事件

`GET /api/sessions/{id}/events`：每条 SSE = `channel_messages` 的一条记录（`id` = seq，`event` = `<channel>.<kind>`，
`data` = 完整信封 `{seq, session_id, run_id, channel, kind, actor, task_id, corr_id, ts, payload}`）；
流式增量是单独的无 `id` 帧（`data: {kind: "text"|"thinking", delta, turn, run_id}`）。支持 `Last-Event-ID` 断点续传。

## 错误码

稳定错误码定义在 `wc-core::ErrorCode`（`code()` 给 `E_xxx`，`http_status()` 给 HTTP 状态）：

| 码 | HTTP | 场景 |
| --- | --- | --- |
| `E_VALIDATION` | 400 | 字段校验失败（带 `field`） |
| `E_BAD_JSON` / `E_BODY_TOO_LARGE` | 400 / 413 | 请求体问题 |
| `E_UNAUTHORIZED` / `E_BAD_CREDENTIALS` / `E_SETUP_REQUIRED` | 401 | 未登录 / 口令或 setup 令牌错误 / 需要先 setup |
| `E_FORBIDDEN` / `E_CSRF` / `E_ORIGIN` / `E_HOST` | 403 | 权限 / CSRF / 来源 / Host 白名单 |
| `E_NOT_FOUND` | 404 | 资源不存在 |
| `E_CONFLICT` / `E_SETUP_DONE` / `E_ACTIVE_RUN` | 409 | 冲突（如记忆跨库重复）/ 已初始化 / 会话有活动运行 |
| `E_APPROVAL_STALE` | 409 | 审批的 `args_hash` 与挂起时不一致 |
| `E_RATE_LIMITED` | 429 | 登录失败限速 |
| `E_ROLE_PROFILE_MISSING` / `E_PROFILE_DISABLED` / `E_CAP_UNSUPPORTED` | 4xx | 角色/模型配置问题 |
| `E_UNKNOWN_SETTING` / `E_SETTING_RANGE` | 400 | 设置项不存在 / 越界 |
| `E_TOOL_DENIED` / `E_TOOL_TIMEOUT` / `E_TOOL_NOT_FOUND` / `E_TOOL_ARGS` | — | 工具层错误（进 tool.result / 事件） |
| `E_APPROVAL_TIMEOUT` / `E_SCOPE_VIOLATION` / `E_PROJECT_UNTRUSTED` | — | 审批超时 / 越界 / 项目未信任 |
| `E_BUDGET_EXHAUSTED` / `E_LOOP_PAUSED` / `E_RUN_INTERRUPTED` / `E_CANCELLED` | — | 运行终态原因 |
| `E_PROVIDER_*` | 502/503/504 | 上游模型错误（可重试性由 `LlmError::retryable` 决定） |
| `E_INTERNAL` | 500 | 内部错误（只返回 `error_id`，细节看日志） |
| `E_LOCKED` / `E_DB_NEWER` / `E_MIGRATION_FAILED` / `E_KEY_MISMATCH` / `E_HOME_NOT_WRITABLE` | — | 启动期致命错误 |
