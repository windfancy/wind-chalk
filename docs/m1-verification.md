# M1 交付与验证记录

> 里程碑：M1 垂直切片 —— 单协议流式对话 + 工具 + 通道 + 工作台 + 目标来源守卫 + 本地 executor 路径（§10）
> 完成时间：2026-12-20｜二进制版本：`wind-chalk 0.0.1`｜schema：v1（未新增迁移）
> 前置备份：`E:\github\wind-chalk-backups\wind-chalk-2026-12-20-1032.zip`

## 交付物清单（按 §10 M1 五条）

| 计划条目 | 落地位置 | 状态 |
|---|---|---|
| **① `wc-llm`：OpenAI 兼容协议**（SSE 解析、流式工具调用拼接、重试、超时、`Provider` trait、假 provider + mock HTTP 测试） | `crates/wc-llm/src/{types,error,openai,fake,runtime}.rs` | ✅ |
| 本地 profile 路径（空 `api_key` 合法、`params.num_ctx` 原样入参、per-profile 超时/并发、`caps.cache` 校验、`is_local` 派生、`cost_usd` 记账留待 M2、`E_CONTEXT_OVERFLOW` 映射、`context_window`/`model_max_context` 拆分校验） | `wc-core::profile`（校验）、`wc-llm::openai`（请求体/超时/并发/错误分类） | ✅ |
| `ModelProfile` 加密存取 + 连通性测试 | `wc-store/src/{secrets,profiles}.rs`（AES-256-GCM）、`POST /api/model-profiles/{id}/test` | ✅ |
| **② `wc-tools`：内置工具 + 风险档 + 作用域 + 截断 + 子进程回收** | `crates/wc-tools/src/{tools,registry,risk,scope,truncate}.rs`：`read/write/edit/grep/find/ls/bash/powershell`（`ask_question` 由 agent 拦截） | ✅ |
| CLI-tool 与 MCP 加载器（"先做列表与加载，UI 后补"） | 未做（推迟到 M4；见「偏差」） | ⚠️ 见偏差 1 |
| **③ `wc-agent`：ExecutionManager 最小版 + 单循环骨架 + 通道事件** | `crates/wc-agent/src/{runner,delta,messages,prompt,store}.rs` + `tests/runner.rs` | ✅ |
| **④ `wc-server`：会话 CRUD、发消息启动运行、steer/followup/cancel/resume、SSE（持久帧 + 瞬时帧）、来源守卫、`/channel`、`/model-profiles`** | `crates/wc-server/src/{api,app,routes,state,agent_store}.rs` | ✅ |
| **⑤ 前端：工作台 + 数据通道面板最小版 + 模型设置页** | `web/js/{main,api,router,store,sse,markdown}.js`、`views/{chat,channel,settings}.js`、`web/css/app.css` | ✅ |

## 关键实现决定（可复核）

| 主题 | 做法 | 位置 |
|---|---|---|
| 通道写入强一致 | `ChannelWriter::flush()` 屏障：运行收尾 `await flush()`，保证「运行结束」与「事件已落库」对调用方一致 | `wc-channel/src/writer.rs` |
| 瞬时增量 | `DeltaBus` 广播 `DeltaEvent{session,turn,kind,delta}`；SSE `execution.delta` **不带 `id`**（不污染 `Last-Event-ID`）；不落库、不进通道 | `wc-agent/src/delta.rs`、`wc-server/src/routes.rs` |
| 序号空间 | `messages` 与 `channel_messages` 共用 `sessions.next_seq`（消息占号不进通道表，通道 seq 允许空洞） | `wc-store/src/chat.rs` |
| 会话互斥 | `sessions.active_run_id`（DB 层）+ `RunManager`（进程内取消令牌登记）双层 | `wc-store/src/chat.rs`、`wc-agent/src/runner.rs` |
| 来源守卫 | `Host` 白名单 → `Origin` 同源 → `Sec-Fetch-Site` → 非 GET 的 `X-WC-CSRF`；`Authorization: Bearer <api-token>` 免 CSRF；**免登录模式同样生效** | `wc-server/src/app.rs` |
| CSRF token | `hex(sha256("wc-csrf-v1" ‖ secret.key)[..16])`，由 `GET /api/auth/me` 下发 | `wc-server/src/state.rs` |
| 密钥加密 | AES-256-GCM（`nonce(12) ‖ ciphertext`）；损坏/密钥不匹配一律 `E_KEY_MISMATCH`，不静默重生 | `wc-store/src/secrets.rs` |
| 本地 profile 校验 | 本地端点必须显式 `context_window ≥ 32000` 且 `caps.cache ≠ none`；`context_window ≤ model_max_context`；`num_ctx ≤ model_max_context`；`thinking` 与 `caps.thinking=none` 冲突报错 | `wc-core/src/profile.rs` |
| 工具风险档 | 与 wind-pi 对齐：`read/grep/find/ls` = low；`write/edit/bash/powershell` = medium；默认上限 medium | `wc-tools/src/registry.rs` |
| 工具参数错误 | 模型发来的 `arguments` 不是合法 JSON → `failed` + `E_TOOL_ARGS`，不 panic、不执行 | `wc-agent/src/runner.rs` |
| 文件工具作用域 | 词法规范化 → 再展开符号链接与 Windows `\\?\` 长路径前缀 → 与同样规范化的根比较（顺带修好 `C:\...` 与 `\\?\C:\...` 前缀不一致导致误判越界） | `wc-tools/src/scope.rs` |
| 子进程回收 | 超时/取消 → Windows `taskkill /PID <pid> /T /F`、Unix `kill(-pid)` + 兜底 `child.kill()` | `wc-tools/src/tools.rs` |
| 会话默认工作目录 | `sessions.cwd`，缺省取服务进程 cwd | `wc-server/src/api.rs` |

## 验证路径（可复跑）

```powershell
cd E:\github\wind-chalk
./scripts/verify.ps1 -Quick     # fmt + clippy -D warnings + test + 架构测试 + web 检查
cargo build --release
./scripts/smoke.ps1             # 真二进制端到端（23 项）
```

### 实测结果（2026-12-20）

- `cargo fmt --all -- --check` / `cargo clippy --workspace --all-targets -- -D warnings`：通过
- `cargo test --workspace`：**237 项通过**
  （wc-core 40、wc-store 45、wc-tools 36、wc-llm 31、wc-channel 8、wc-agent 8 单元 + 12 集成、
  wc-server 5 单元 + 25 HTTP 集成、wind-chalk 17、architecture 10）
- `cargo build --release`：通过
- `scripts/smoke.ps1`（release 二进制）：**23 项全部 PASS** ——
  含 `write without csrf rejected (403)`、`session created with csrf`、`invalid local profile rejected with field errors`、
  `profile created without echoing key`、`api key not in logs`、`message without any profile reports missing profile`、
  `channel endpoint reachable`、`session deleted`、`second instance refused (E_LOCKED)`、`doctor runs`
- `node --check`：`web/js` 全部通过（9 个文件）
- 本机无本地模型端点（`127.0.0.1:11434/8080/1234` 都未监听），所以本地 profile 的「真端点」一栏由 mock HTTP 覆盖（见下）

### 测试覆盖的关键行为

**wc-llm（mock HTTP 真起 axum 服务）**
- SSE 解析：`content` / `reasoning_content` / 流式 `tool_calls`（分块拼接）/ `usage`（含 `cached_tokens`、DeepSeek `prompt_cache_hit_tokens`）/ `finish_reason`
- 请求体：`stream:true`、`tools[]`、`tool_choice`、`temperature`、`max_tokens`、profile `params`（`num_ctx`）并入顶层；**空密钥不发 `Authorization`**，有密钥发 `Bearer`
- 重试：5xx 连续两次后成功（3 次调用）；重试耗尽报 `Transient` 且调用数 = 1+2；**上下文超限不重试**（`E_CONTEXT_OVERFLOW`）；429 遵守 `Retry-After: 1`（实测等待 ≥900ms）
- 流损坏 → `E_PROVIDER_BAD_STREAM`；200 流里塞 `error` 对象也能识别为上下文超限
- 未实现协议（anthropic/google/bedrock）→ `Config` 错误（M2 落地）

**wc-tools**
- `read` 分段（offset/limit）、越界路径 `E_SCOPE_VIOLATION`、`write` 自动建父目录
- `edit` 唯一匹配（0 处 / 多处都失败）
- `grep` 正则 + `literal` + `ignore_case`、非法正则 → `E_TOOL_ARGS`
- `find` glob（`*`/`?`）并跳过 `node_modules`；`ls` 排序
- shell：退出码与 `[exit code: N]`、非零退出=failed、600ms 超时→`Timeout` 且杀子进程、取消令牌→`Cancelled`、命令在 workdir 内执行

**wc-agent（假 Provider + 内存存储）**
- 纯文本运行：`run.state`→`role.call`→`done`，消息落库顺序、run 终态
- 工具循环：`tool.call`/`tool.result`（risk=low）；第二轮请求带 `tool` 消息与 `tool_call_id`；`tool_calls` 表 upsert
- 增量只走 `DeltaBus`，通道里**没有**任何 `*delta*` 消息
- 取消：半截流场景 80ms 后取消 → `cancelled` 且 `done` 记录 outcome
- Provider 错误（上下文超限 / 流损坏）→ `execution.error` + run `failed`，半截文本仍落库
- `steer` 输入进入本轮请求并落库；`max_turns` 耗尽→`failed`；`ask_question` → `denied` + `ask_question_unavailable` notice；超上限工具被拒且模型可见原因；非法 JSON 参数 → `E_TOOL_ARGS`

**wc-server（tower `oneshot`）**
- `auth/me` 下发 32 位 CSRF；无 CSRF 的写请求 403 `E_CSRF`；跨源 `Origin` 403 `E_ORIGIN`（即使 CSRF 正确）；同源 + CSRF 放行；Bearer token 免 CSRF、错 token 仍需 CSRF
- 会话 CRUD、缺失 cwd 校验、未知会话 404、空消息校验、`followup` 无活动运行 409
- Profile：本地 profile 缺窗口/缓存 → 400 且逐字段列出；合法 profile 201 且响应与列表都不含明文密钥；重复名 400；激活/删除/404
- `/channel` 过滤（channel / after）与非法 channel 400
- **端到端**：建 profile（指向 mock 端点）→ 激活 → `/test` 连通性（`ok:true` + `first_byte_ms`）→ 建会话 → 发消息 201 → 轮询通道拿到 `run.state`/`role.call`/`done`（`usage.input=12`）→ `/messages` 得到 `user`+`assistant`（文本 `hello world`）→ 会话 `running=false` 且 `active_run_id=null`
- **SSE 增量**：先建连接再发消息，收到 `event: execution.delta` 且**确认帧内没有 `id:` 行**，内容含 `streamed`；最终收到 `system.done`

## 与计划的偏差（均记录在案）

1. **CLI-tool / MCP 加载器未做**：§10 M1 写「先做列表与加载，UI 后补」，实际推到 M4（与审批门一起做更有意义：项目级配置要过信任门）。当前工具源只有内置工具。
2. **`ask_question` 只做了通道语义占位**：M1 没有前端问答卡片（计划在 M4/M6），当前返回 `denied` + `ask_question_unavailable` notice，模型会收到「当前版本无法提问，请基于已有信息继续」。`questions` 表已在 schema 里（M3/M4 直接用）。
3. **`resume` 是简化版**：为被中断的会话新建一个运行（沿用或指定 goal），**不做**「从最后一个已完成节点/step 边界继续」——那需要 M3 的 checkpoint。
4. **瞬时不带 `message_id`**：计划 §7.3 的瞬时帧字段是 `{run_id, message_id, turn, delta}`，实现改为 `{session_id, run_id, turn, kind, delta}`（助手消息在轮次结束才落库，没有 id 可用；前端靠 `system.role.call` 触发重取消息）。M3 若需要 message_id 再补。
5. **`cost_usd` 记账未做**：模型目录与价格表在 M2（`/api/usage` 也是 M2），M1 只把 `usage` 记进 `runs.spent_tokens` 与 `system.role.call` 事件。
6. **工具参数摘要不是密码学哈希**：`args_digest` 目前是「去空白后截断 80 字符」的展示用摘要；审批用的 `sha256(canonical_json)` 在 M4 落地。
7. **子进程回收用 `taskkill /T /F`**（Windows）而非 Job Object：树杀效果等价，Job Object 的硬保证在 M4 安全加固里换（`windows-sys` 依赖那时再加）。
8. **`wc-server` 多了 `agent_store.rs`**：`AgentStore` trait 在 `wc-agent`、实现在 `wc-server`，因为架构测试要求 `wc-store` 不依赖 `wc-agent`（§3.2 依赖方向）。这层很薄（~120 行转发）。
9. **前端未做 markdown 高亮 / 虚拟滚动 / 键盘快捷键（除 Ctrl+Enter）**：M6 打磨项。
10. **`token` 子命令在 M0 已提前落地**，HTTP 侧 Bearer 校验在 M1 生效（`Authorization: Bearer <token>` 免 CSRF）。

## 下一步（M2 起点）

M2（乐观 8d / 现实 10d）：Anthropic / Google / Bedrock 三协议、`ModelRuntime`（角色解析、参数映射与能力矩阵、降级链、`complete_json` 含修复重试、用量回调）、模型目录/价格/限流、角色与设置项注册表（`/api/roles`、`/api/settings`、UI）、三分管理器上下文与统一阈值压缩器（分块 map-reduce、压缩契约与钉住项校验、`effective_keep` 钳制）、`digest` 角色、本地 profile 增强（`is_local` 用量占比、熔断、`E_CONTEXT_OVERFLOW` 自动压缩重试）。

编码前先出 M2 任务清单并确认；开始前先跑 `scripts/backup.ps1`。
