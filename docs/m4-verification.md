# M4 交付与验证记录

2026-12-20。本里程碑围绕「审批门、不可信边界、预算/循环守卫、鉴权加固」交付，并给出一条完整的
「高风险工具 → 挂起审批 → 人工决定 → 执行/拒绝」链路。仅项目级配置加载器接入信任门与 `ask_question`
问答卡片按计划归 M6；`escalation.target` 未做，见末尾「未完成项」。

## 交付物清单（按 §10 M4 + DoD）

### `wc-tools`

- `src/gate.rs`（新增）
  - `ApprovalRule`：`string`（子串）/ `regex` / `argv_prefix`（仅简单命令，含管道、重定向、替换、换行时不匹配）。
  - `RuleEntry { id, rule, reason }`，命中的 `id` 随审批请求/事件带出，UI 可说明「命中了哪条规则」。
  - `GateConfig { allow_risk, deny_rules, approval_rules, approval_timeout }`，默认 `allow_risk = Medium`、超时 600s。
  - **固定求值顺序**：硬拒规则 → 会话授权 `(tool, scope_key)` → 风险上限 → 审批规则 → 允许（`Gate::evaluate_scoped`）。
  - `canonical_json`：对象键排序、无空白、非 ASCII 不转义、数字保持原精度；`args_hash = sha256(tool + "\n" + canonical_json(args))`。
  - `scope_key`：shell 工具取 argv 前两项（复合命令用整条命令），文件工具取 `tool@workdir`，其它用工具名。
  - `ApprovalRequest`（含 `args_hash`、`scope_key`、`risk`、`rule_hit`）、`ApprovalDecision`（`allow_once` / `allow_session` / `deny`）、
    `ApprovalHandler`（async trait，超时由调用方控制）、`DenyAllApprovals`、`rules_summary`。
- `src/output.rs`（新增）
  - `wrap_untrusted(tool, output) -> WrappedOutput { text, nonce }`：8 字节随机 hex nonce，
    形如 `<<<UNTRUSTED_TOOL_OUTPUT nonce=… tool=bash>>> … <<<END_UNTRUSTED_TOOL_OUTPUT nonce=…>>>`。
    nonce 每次不同，伪造的结束标记无法闭合数据块；`BOUNDARY_NOTICE` 写进 system prompt。
- `risk.rs`：`RiskLevel` 加 `Serialize/Deserialize`（`snake_case`），供规则/审批事件复用。
- `Cargo.toml`：新增 `sha2`、`hex`、`getrandom`、`regex`（`=1.13.2`）。

### `wc-core`

- `settings.rs` 新增三个注册项（均带默认值/范围校验）：
  - `tools.approval_rules`（Str，默认 `"[]"`）
  - `tools.deny_rules`（Str，默认含 `deny-rm-root` 正则 `rm -rf /`）
  - `tools.approval_timeout_seconds`（Int，默认 600，范围 5–86400）

### `wc-agent`

- `src/guard.rs`（新增）
  - `Budget { max_tokens, max_turns, reserve_turns }`：`from_lookup` 读 `limits.budget_tokens` / `limits.max_turns`（默认 0 = 不限 / 40），
    `tokens_exhausted` / `turns_exhausted` / `in_wrap_up`（剩余轮次 ≤ 2 进入收尾区）。
  - `LoopDetector`：同签名（`tool + scope_key + canonical args`）+ 同结果哈希连续计数；`should_nudge` 保证同签名只提示一次；`reset()` 清计数。
  - `LoopAction { Notice, Pause, Fail }`（`loop.on_repeat`）。
- `src/runner.rs`
  - `RunSpec` 新字段：`gate`、`approvals`、`boundary_wrap`（默认开）、`budget`、`loop_threshold`（默认 3）、`loop_action`（默认 notice）、
    `tool_evidence`、`loops`、`prior_spent_tokens`。
  - `gate_check`：审批前不发执行；发 `execution.approval.requested`（含完整 args、args_hash、scope_key、rule_hit、timeout_seconds）
    与 `execution.approval.resolved`（decision / decided_by：`human` / `timeout` / `system` / `rule`）；`allow_session` 写回会话授权；
    超时与「无处理器」都按拒绝处理；执行前再核一次 `args_hash`（TOCTOU）。
  - 工具输出：可选落证据库（`kind = "tool_output"`，写库前过 `wc_core::redact::scrub_secrets` 脱敏，`attach_tool_evidence`，
    `tool.result` 事件带 `evidence_id`）→ digest → `wrap_untrusted` → 回给模型；system prompt 追加 `BOUNDARY_NOTICE`。
  - 预算：tokens 用尽或轮次达上限 → 发 `system.notice{code:"budget_exhausted"}` 并终态 `budget_exhausted`；
    进入收尾区时注入一次「请停止探索并给出结论」提示；`prior_spent_tokens` 让重启/恢复后的剩余预算与 `usage_ledger` 一致。
  - 循环：命中发 `system.notice{code:"loop_detected"}`，按 `loop_action` 注入提示 / 终态 `paused` / 终态 `failed`；计划路径同样生效（`NodeTurnOutcome::Paused`）。
  - `AgentStore::session_spent_tokens`（默认 0）供业务层传入历史花费。
- `src/lib.rs`：导出 `guard` 模块与 `Budget` / `LoopAction` / `LoopDetector` / `LoopVerdict`。

### `wc-store`

- `src/auth.rs`（新增）：`user_count` / `find_user` / `create_user` / `create_web_session` / `web_session_user`（含过期清理与 `last_seen_at` 刷新）/
  `delete_web_session` / `purge_expired_web_sessions`（用既有 `users` / `web_sessions` 表，无新迁移）。
- `chat.rs`：`TERMINAL_RUN_STATUSES` 加入 `"paused"`（暂停会释放 `active_run_id`，恢复 = 新运行）；`SessionRow` 增 `cwd_trusted`；
  新增 `mark_sessions_trusted(cwd)`。
- `usage.rs`：新增 `session_spent_tokens(session_id)`（`SUM(input_tokens + output_tokens)`）。

### `wc-server`

- `src/approvals.rs`（新增）：`ApprovalRegistry` 挂起审批（`oneshot`）、`list_pending`（清理过期）、`resolve(id, decision, args_hash)`
  （`args_hash` 不一致 → `E_APPROVAL_STALE` 并按拒绝处理，`NotFound` → 404），`impl ApprovalHandler`。
- `src/auth.rs`（新增）：Argon2id 口令哈希/校验（PHC 字符串，`argon2 =0.6.0`）、随机 token 与 `sha256` 摘要、
  `wc_session` cookie（HttpOnly + SameSite=Strict + Path=/ + 7 天）、`LoginLimiter`（5 次/5 分钟按用户名限速）、
  `AuthUser`（`local` / `bearer` / `session` / `anonymous`）。
- `api.rs`
  - 会话级审批门缓存：`gate_for`（同一会话复用同一个 `Gate`，`allow_risk` / `approval_rules` / `deny_rules` / `approval_timeout_seconds` 来自设置）；
    `delete_session` 调 `drop_gate`（会话授权随会话销毁）。
  - `spawn_run` 注入 `gate` / `approvals` / `budget` / `loop_threshold` / `loop_action` / `tool_evidence = true` /
    `boundary_wrap = true` / `prior_spent_tokens`（取 `usage_ledger` 汇总），作为参数从 post/resume 传入。
  - 新端点：`GET /api/approvals?session_id=`、`POST /api/approvals/{id}/decide`（`{decision, args_hash}`）、
    `GET /api/trust`、`PUT /api/trust`（`{dir, approve}`；信任记录 = 规范化目录 + `sha256(.wind-chalk/{mcp.json,cli-tools.json,skills,prompt-templates})`）、
    `POST /api/setup`（首次管理员，需 `keys/setup-token` 一次性令牌）、`POST /api/auth/login`（Argon2id + 限速 + cookie）、
    `POST /api/auth/logout`；`/api/auth/me` 增 `authenticated` / `via` / `auth_required` / `needs_setup`。
  - 会话视图增 `cwd_trusted` 与 `has_project_config`（目录下有无 `.wind-chalk/mcp.json` / `cli-tools.json`）。
- `app.rs`：`auth_guard` 中间件（需登录模式：先 Bearer API token，再 `wc_session` cookie；
  公开：`/api/health`、`/api/version`、`/api/auth/me`、`/api/auth/login`、`/api/setup` 与 GET 静态资源；其余 401 `E_UNAUTHORIZED`）——
  回环 + `auth=auto` 仍注入本机管理员，行为不变；`security_headers` 补 `Cache-Control: no-store`（/api）与 `form-action 'self'`
  （CSP 其余早已存在）。注册上述 3 条鉴权路由与 M4 审批/信任路由。
- `state.rs`：`approvals`、`gates`、`setup_token`、`login_limiter`、`auth_required()`；补回被误删的 `started_at_ms` / `version`。
- `agent_store.rs`：`session_spent_tokens` 转发到 `wc-store`。
- `serve.rs`（二进制）：需登录且无账户时生成一次性 setup token（0600 写 `keys/setup-token` 并在控制台打印一次）。

### 前端

- `api.js`：`approvals` / `decideApproval` / `trust` / `putTrust` / `setup` / `login` / `logout`。
- `main.js`：启动时看 `/api/auth/me`——`needs_setup` 渲染首次 setup 表单（用户名/口令/一次性令牌），
  `auth_required && !authenticated` 渲染登录表单；需登录模式在顶栏放「退出登录」。
- `views/chat.js` + `css/app.css`：**审批卡片**（完整参数 JSON、风险、命中规则或「风险上限」、`args_hash` 与作用域、
  「仅本次允许 / 本会话同类允许 / 拒绝」三个按钮，决定时回显 `args_hash`）；SSE 收到 `approval.requested/resolved` 增删卡片；
  切会话时拉取挂起列表；`paused` 视为非运行态；**项目信任横幅**（`has_project_config && !cwd_trusted` 时常驻 + 「信任此目录」按钮）。
- `views/settings.js`：新增「安全与项目目录信任」卡片（已信任目录列表 + 批准/撤销；风险上限、审批规则、硬拒规则、
  审批超时、loop 阈值/动作已在「运行限制」区随注册表自动列出）。

## DoD 逐项对照

| DoD | 结果 | 证据 |
| --- | --- | --- |
| 高风险工具审批前不执行 | ✅ | `runner::m4_high_risk_tool_not_executed_before_approval_deny`（`out.txt` 不存在、`tool.result.status = denied`） |
| 审批后改参数被哈希拦截 | ✅ | `approvals::tests::wrong_args_hash_denies_and_removes_the_entry`（`E_APPROVAL_STALE`，oneshot 收到 `Deny`）；agent 侧执行前二次校验 `args_hash`（`gate_check`） |
| 会话授权仅在同会话且 `(tool, scope_key)` 内生效 | ✅ | `runner::m4_approved_tool_runs_and_allow_session_covers_repeat_call`、`m4_allow_once_asks_again_next_time`、`m4_session_grant_does_not_leak_across_gates`、`gate::session_grant_…` |
| 硬拒规则不进审批 | ✅ | `gate::deny_rule_wins_over_everything`、`runner::m4_hard_deny_rule_blocks_without_asking_human`（`decided_by = rule`） |
| 审批超时/无处理器按拒绝 | ✅ | `runner::m4_no_handler_means_deny_and_timeout_means_deny`（`decided_by = system` / `timeout`） |
| 预算耗尽 → wrap-up → `budget_exhausted` | ✅ | `runner::m4_turn_budget_wraps_up_and_ends_budget_exhausted`、`guard::budget_thresholds` |
| 重启后剩余预算正确 | ✅ | `runner::m4_token_budget_exhausted_including_prior_spend`（`prior_spent_tokens = 1200 > 1000` → 0 轮结束且不调模型）；服务层 `prior_spent_tokens` 来自 `usage_ledger` 汇总 |
| 重复调用 3 次触发 | ✅ | `runner::m4_repeated_tool_call_triggers_notice_then_pause`（notice 一次后继续 / pause → `paused`）、`m4_fail_loop_action_fails_the_run`、`guard::loop_detector_*` |
| 输出边界包裹单测 | ✅ | `output::*` 4 个单测（含伪造结束标记）；`runner::m4_tool_output_wrapped_with_nonce_and_saved_as_evidence` |
| 工具输出 → 证据 + 脱敏（M3 遗留） | ✅ | 同上测试：`tool.result` 带 `evidence_id`；写库前 `scrub_secrets` |
| 审批事件可见 | ✅ | `runner::m4_approval_rule_triggers_on_command_and_records_args_hash` |
| 需登录模式（非回环 / `auth=required`） | ✅ | `http.rs::auth_required_mode_blocks_api_but_allows_public_paths` |
| 首次 setup 需一次性令牌 | ✅ | `http.rs::setup_needs_token_and_creates_admin_session` |
| 口令登录 / cookie / 登出 | ✅ | `http.rs::login_verifies_password_issues_cookie_and_logout_invalidates_it`、`auth::password_hash_round_trips_…`、`auth::tokens_and_cookies` |
| 登录限速 | ✅ | `http.rs::login_is_rate_limited_after_five_failures`（429 + `Retry-After`）、`auth::limiter_locks_after_five_failures_and_clears_on_success` |
| API token 仍可用 | ✅ | `http.rs::bearer_api_token_works_in_password_mode`；`wind-chalk token new/revoke/list`（M0） |
| 安全响应头 / CSP / no-store | ✅ | `http.rs::security_headers_are_applied_to_every_response`、`api_responses_carry_no_store_and_security_headers` |
| 回环 auto 仍免登录 | ✅ | `http.rs::auto_mode_on_loopback_stays_password_free`；smoke 四项 auth 检查 |
| 非回环 Host 白名单 | ✅（M1 已有） | `app.rs::host_allowlist`；smoke 回归（bad Host 403） |
| 未信任项目目录不加载 `mcp.json`/`cli-tools.json` | ⛔ 未做 | 加载器属 M6；`/api/trust`、摘要、`has_project_config` 与前端信任横幅已就绪 |

## 验证路径（可复跑）

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\verify.ps1 -Quick
cargo build --release
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\smoke.ps1
```

### 实测结果（2026-12-20）

- `verify.ps1 -Quick`：**全部通过**（fmt / clippy `-D warnings` / workspace 测试 / 架构测试 / `node --check`）。
- 测试总数：**411**（wc-tools 52、wc-agent 91（lib 51 + m2 10 + m3 6 + runner 24）、wc-core 57、wc-llm 64、
  wc-server 50（lib 13 + http 37）、wc-store 61、wc-channel 8、wind-chalk 17、architecture 10；doc-test 均为 0）。
  - 新增：wc-tools 15（gate 11 + output 4）、wc-agent guard 6 + M4 集成 12、wc-server lib 4（approvals）+ 7（auth）+ http 7（鉴权）。
- `smoke.ps1`：**48 项检查全部通过**（M4 共 12 项：8 项审批/信任 + 4 项 auth：auto 模式报告 / setup 被拒 / auto 登录 / 登出）。
- `cargo build --release` 成功。

## 关键实现决定

1. **审批门是「无状态判定 + 有状态授权」**：`Gate` 只存规则与会话授权，挂起等待由 `ApprovalHandler` 实现方负责，
   超时由调用方（agent）用 `tokio::time::timeout` 包裹；`wc-tools` 不依赖 tokio 定时器。
2. **会话授权键与求值共用 `scope_key`**：`gate_check` 传 `workdir` 调 `evaluate_scoped`；初版两者键不一致导致
   `allow_session` 第二次仍要问人，已被 `m4_approved_tool_runs_and_allow_session_covers_repeat_call` 抓住并修好。
3. **`args_hash` 三处一致**：请求、通道事件、审批决定都带同一哈希；服务端校验不匹配直接拒且不再保留 pending；
   agent 执行前再核一次作为第二道闸。
4. **预算口径**：`prior_spent_tokens` 取自 `usage_ledger` 会话汇总，不依赖内存状态、不需要新迁移；轮次与 token 上限统一收敛为 `budget_exhausted`。
5. **循环签名**：`tool + scope_key + canonical_json({"arguments": <原始参数字符串>})` + 结果哈希；只看连续重复。
6. **信任记录**：`trust.json` 每条 = `{dir, sha256, approved_at}`；摘要把目录名、文件内容、skills/prompt-templates 文件名一起哈希，
   改动后旧记录自动对不上。
7. **鉴权中间件层序**：`security_headers` → `request_id` → `host_allowlist` → **`auth_guard`** → `csrf_and_origin` → body limit；
   `auth_guard` 插入 `AuthUser` 扩展，`auth_me` 用 `Extension<AuthUser>` 取身份。登录/setup 仍受 CSRF 保护
   （`/api/auth/me` 公开并返回 csrfToken）。`serve.rs` 先写 `keys/setup-token` 再装 `AppState`（否则加载不到）。
8. **`paused` 作为终态**：加入 `TERMINAL_RUN_STATUSES` 释放 `active_run_id`，恢复即开一次新运行。

## 第二轮补充（同日）

### 问答通道（`ask_question`，§5.5）

- `wc-store/src/questions.rs`（新增）：既有 `questions` 表（`0001_init.sql` 早在内，无需新迁移）上的
  `insert_question` / `answer_question` / `finish_question` / `list_pending_questions` / `get_question` / `prune_expired_questions` / `cancel_pending_questions`。
- `wc-agent/src/question.rs`（新增）：`QuestionRequest`（`prompt = {question, options?}`）、`QuestionHandler`（`ask` 返回 `Option<String>`，
  `None` = 超时/取消）、`NoQuestions`、`normalize_prompt`（校验 `question` 必填、滤掉非字符串选项）。
- `wc-agent/src/runner.rs`：
  - `ask_question` 作为工具规格正式广告给模型（之前不在 `ToolRegistry` 也不在 tool specs 里）；
  - `RunSpec` 新字段 `questions`、`question_timeout`（默认 30 分钟，读 `limits.question_timeout_seconds`）；
  - `ask_user`：发 `execution.question.asked`（`question_id` / `prompt` / `expires_at_ms`）→ 挂起等回答（有界超时）→
    回答发 `execution.question.answered{status=answered, answer}`，工具结果 `用户回答：…`；
    超时/无人值守发 `status=timeout`，工具结果「用户未回答（超时或无人值守）…」；参数缺 `question` → `E_TOOL_ARGS` 失败。
- `wc-server/src/questions.rs`（新增）：`QuestionRegistry`（挂起 `oneshot` + 落库 `questions`：`ask` 先插 pending，回答写 answered，
  取消/超时写 timeout/cancelled），`AnswerError::{NotFound, AlreadyAnswered}`；`state.questions` 随会话删除/取消运行清理。
- `wc-server/src/api.rs` + `app.rs`：`GET /api/questions?session_id=`（先清理过期行）、`POST /api/questions/{id}/answer {answer}`（空回答 400）；
  `cancel_session` / `delete_session` 调 `cancel_for_session` + `cancel_pending_questions`。
- 前端：`api.questions` / `api.answerQuestion`；`chat.js` 问答卡片（问题文本、选项按钮、自由输入），SSE 监听
  `execution.question.asked/answered` 增删，切会话时拉 pending。

### 升级（§4.8，最小闭环）

- `wc-agent/src/guard.rs`：`EscalationConfig { enabled, target, tool_args_failures }`（默认 `true` / `Pause` / 3）与 `EscalationTarget`；
  `args_failures_tripped`。设置项 `escalation.tool_args_failures`（Int 默认 3，0=关）。
- `runner.rs`：对话循环里统计「工具参数不是合法 JSON」的连续次数（成功解析即清零），达到阈值 →
  发 `system.notice{code:"escalation", reason:"tool_args_failures", target}` 并终态 `paused`（不外发）。
  云端 executor 自动升级未接（`target=cloud_executor` 时同样按 `paused` 处理并如实记在 notice 里）。

### 鉴权补充

- `POST /api/auth/password {current_password, new_password}`：需会话 cookie 登录；Argon2id 校验旧口令，新口令 ≥ 10 位；
  成功后删该用户全部 Web 会话并给当前会话换新 cookie（`wc-store::auth::update_user_password` / `delete_user_web_sessions`）。
- 审计：`tracing` 事件 `auth.setup.created` / `auth.login.ok` / `auth.login.failed` / `auth.login.rate_limited` /
  `auth.logout` / `auth.password.changed` / `auth.password.failed`（进服务日志，日志已过 `scrub_secrets`）。

### 会话预算条

- `GET /api/sessions/{id}` 增 `spent_tokens`（`usage_ledger` 汇总）与 `budget_tokens`（`limits.budget_tokens`）；
  聊天页头部显示 `tokens 已用 / 上限`，每次 `system.role.call` 后刷新。

### 第二轮验证

- `verify.ps1 -Quick`：**全部通过**；测试总数 **422**（+11：questions 3、runner 4、http 4；另有 settings/core 调整）。
- `smoke.ps1`：**51 项检查全部通过**（+3：`/api/questions` 空闲为空、未知提问 404、空回答 400）。
- 新增测试：`questions::tests::*`（3）、`runner::m4_ask_question_*`（3）、`m4_escalation_pauses_after_consecutive_tool_arg_failures`、
  `http::questions_endpoints_and_session_budget_fields`、`http::change_password_rotates_hash_and_sessions`。

## 未完成项（明确记录，不当作已完成）

1. **信任门接入加载器**：项目级 `mcp.json` / `cli-tools.json` / `skills` / `prompt-templates` 的加载器属于 M6；
   `/api/trust`、摘要算法、`SessionRow.cwd_trusted` 与前端信任横幅已就绪。
2. **`escalation.target = cloud_executor` 的自动升级**：需先把云端 executor 接入运行链（当前仅 `pause` 闭环；
   另外 `eval_loops` / `context_overflows` / `provider_failures` 三个升级条件未接）。
3. **0.0.0.0 启动路径的冒烟**：需先配 `server.allowed_hosts`；测试已用 `auth=required` 在回环上覆盖同一套鉴权代码路径，非回环完整冒烟归 M7。
4. **问答卡片前端未做自动化测试**（后端链路有集成测试）；`on_timeout=abort` 配置项未做（超时始终返回未回答给模型）。

## 下一步（建议顺序）

1. M5 记忆（L1–L3、`/api/memory*`、候选审阅）；
2. M6 把信任门接到 `mcp.json` / `cli-tools.json` / skills 加载器；
3. M7 前补非回环 `0.0.0.0` 启动的 setup/login 冒烟。
