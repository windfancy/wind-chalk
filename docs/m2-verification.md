# M2 交付与验证记录

> 里程碑：M2 —— 四协议 + 多模型角色编排 + 统一阈值压缩 + 用量台账（§10）
> 完成时间：2026-12-20｜二进制版本：`wind-chalk 0.0.1`｜schema：**v2**（新增迁移 `0002_usage_is_local`）
> 前置备份：`E:\github\wind-chalk-backups\wind-chalk-2026-12-20-1050.zip`

## 交付物清单（按 §10 M2 五条 + DoD）

| 计划条目 | 落地位置 | 状态 |
|---|---|---|
| **① 四协议**：Anthropic / Google / Bedrock + 既有 OpenAI 兼容 | `wc-llm/src/{anthropic,google,bedrock}.rs`（共用 `sse.rs` 帧解析骨架与 `http.rs` 重试/超时）、`error.rs` 错误归类 | ✅ |
| `ModelRuntime`（角色解析、参数映射与能力矩阵、降级链去环≤4 跳、`complete_json` 含修复重试、用量回调、熔断） | `wc-llm/src/runtime.rs`（`ModelRuntime` / `CallMeta` / `RoleStream`）、`wc-core/src/roles.rs`（纯逻辑解析 + 校验） | ✅ |
| 模型目录 + 版本化价格表 | `wc-llm/src/catalog.rs`（8 个条目 + 别名 + 价格 + `CATALOG_VERSION`） | ✅ |
| **② 角色与设置项**：`Role`/`RoleBinding`/`fallbacks` + 校验；设置注册表 + `/api/settings` | `wc-core/src/{roles,settings}.rs`、`wc-store/src/roles.rs`（`role_bindings` + `config_kv` 设置覆盖）、`wc-server/src/api.rs` | ✅ |
| **③ 三分管理器上下文视图 + 统一阈值压缩器**（分块 map-reduce、压缩契约 + 钉住项确定性校验、`effective_keep` 钳制、降级阶梯）+ `digest` 角色 + planner/compactor 接角色 | `wc-agent/src/context.rs`（`ContextView`/`compact_context`/`ContractSummary`/`PinnedItems`）、`digest.rs`、`planner.rs`、`runner.rs`（压缩/溢出重试/digest/规划/用量入账） | ✅ |
| **④ 用量台账**：`usage_ledger` 写入 + `/api/usage`（含本地/云端占比）+ `/api/roles` | `wc-store/src/usage.rs`、迁移 0002、`wc-server/src/api.rs::{get_usage,list_roles,put_roles}` | ✅ |
| **⑤ 前端**：角色配置页、用量面板、设置页压缩阈值（单处配置） | `web/js/views/{roles,usage}.js`、`settings.js`（运行设置卡片，按注册表自动渲染）、`api.js`/`router.js`/`main.js`/`index.html` 路由 | ✅ |

## 关键实现决定

| 主题 | 做法 | 位置 |
|---|---|---|
| 阈值口径 | `threshold = context_window / 100 * percent`（与 wind-pi 整除口径一致）；三个管理器用**同一份** `CompactionConfig` | `wc-agent/src/context.rs` |
| `effective_keep` | `min(keep_recent_tokens, threshold/2)`——避免 8k 窗口配 20k 保留量导致压缩永远无效 | 同上 |
| 分块上限 | `chunk_budget = min(compactor 窗口×percent, chunk_tokens=24576)`，map → reduce 两层 | 同上 |
| 压缩契约 | 摘要必须是五节 JSON（open_tasks/decisions/files_touched/errors/next_step），走 `complete_json`（自带修复重试） | 同上 |
| 钉住项 | 末条用户请求 / 已改文件路径（从 `write`/`edit` 参数抽）/ 未解决错误的**关键句**（有 `[exit code: N]` 用它，否则末行）；用代码做子串比对，不调模型 | `PinnedItems::{from_messages,missing_in}` |
| 降级阶梯 | 契约不过 → 跳过当前 profile 用链下一跳重试 → 仍不过 → 硬裁剪 + `degraded=true` + 告警；每跳都进 `context.compaction.*` 事件 | `compact_context` |
| 上下文溢出 | provider 报 `E_CONTEXT_OVERFLOW` → **强制压缩一次再重试同一轮**（不直接判 run 失败） | `runner.rs` |
| 熔断 | 同一 profile 连续失败 3 次 → 60s 内跳过（链上记「熔断中」） | `wc-llm/src/runtime.rs` |
| 计划开关 | `planning.enabled`（默认 false）+ 必须**显式绑定** planner 角色才生成；不配 roles 时行为与 M1 一致 | `api.rs::spawn_run`、`ModelRuntime::is_explicitly_bound` |
| Bedrock 认证 | 用 Bedrock API key（`Authorization: Bearer`）；SigV4 留待后续（见偏差） | `wc-llm/src/bedrock.rs` |
| 单模型兼容 | 只有一个 profile 且未激活时自动当激活用（保持 M1 行为） | `api.rs::load_runtime` |
| 工具名回传 | `ChatMessage.tool_name` / `MessageContent.tool_name`（Gemini `functionResponse`、Bedrock `toolResult` 需要） | `wc-llm/src/types.rs`、`wc-agent/src/messages.rs` |

## 验证路径（可复跑）

```powershell
cd E:\github\wind-chalk
./scripts/verify.ps1 -Quick
cargo build --release
./scripts/smoke.ps1
```

### 实测结果（2026-12-20）

- `cargo fmt --all -- --check` / `cargo clippy --workspace --all-targets -- -D warnings`：通过
- `cargo test --workspace`：**319 项通过**
  （wc-core 57、wc-store 51、wc-llm 64、wc-tools 36、wc-channel 8、wc-agent 21 单元 + 12 runner + 10 m2、wc-server 5 单元 + 28 HTTP、wind-chalk 17、architecture 10）
- `cargo build --release`：通过
- `scripts/smoke.ps1`（release 二进制）：**30 项全部 PASS**，M2 新增 7 项——`settings lists compaction threshold`、
  `settings rejects out-of-range value`、`settings accepts valid value (source=db)`、`roles rejects unknown profile`、
  `roles accepts valid binding`、`roles reports resolved chain`、`usage endpoint reachable`
- `node --check`：`web/js` 全部通过（11 个文件）

### M2 DoD 逐项对照

| DoD | 证据 |
|---|---|
| 假 provider 记录调用序列：工具循环→executor、计划生成→planner、压缩→compactor | `crates/wc-agent/tests/m2.rs::role_sequence_planner_executor_compactor_digest_are_all_recorded`（planner 1 次、executor 2 次、digest 1 次、compactor 0 次；通道 `plan.revised` + 三条 `role.call`；用量按角色入账） |
| 四协议各有解析/重试单测（mock HTTP） | OpenAI：`openai.rs` 12 项（SSE/工具拼接/重试/Retry-After/溢出/坏流）；Anthropic：`anthropic.rs` 5 项（`system` 顶层、同角色合并、`tool_use`/`tool_result`、`input_json_delta`、429 重试）；Google：`google.rs` 3 项（parts/`functionCall`/`functionResponse`/thought/usage）；Bedrock：`bedrock.rs` 5 项（event-stream 二进制帧、半帧缓冲、throttling、body 形状、端到端） |
| 能力矩阵不支持的 `thinking` 保存时报错 | `wc-core/src/roles.rs::thinking_is_rejected_for_capability_none_profile` + `profile.rs::thinking_on_unsupported_profile_is_rejected` |
| 不配 roles 时行为与 M1 一致 | `m2.rs::unsupported_thinking_and_fallbacks_do_not_break_the_run`（只绑 executor：digest/压缩自动退化，仍 `completed`）+ M1 的 12 个 runner 测试全绿 |
| 三个管理器在同一 `request_tokens` 下阈值来自同一配置值 | `m2.rs::thresholds_come_from_one_config_for_all_three_managers`（三者都是 25 600；改成 70% 后同时变 22 400） |
| 降级链去环、最多 4 跳 | `wc-core/src/roles.rs` 的 `chain_is_deduped_and_capped_at_four_hops`、`self_reference_does_not_loop`、`missing_or_disabled_profiles_are_skipped_and_reported` |
| 本地 8k 窗口 compactor 分块压完 45k transcript 且钉住项不丢 | `m2.rs::eight_k_compactor_chunks_a_large_transcript_and_keeps_pinned_items`（>40k tokens → 分块数 >1 → 压后更小 → 文件路径与用户请求仍在 → 摘要五节齐全） |
| `digest` 开启后云端 executor 的 `input_tokens` 下降（前后对比入测） | `m2.rs::digest_reduces_the_transcript_tokens_sent_to_the_executor`（同一段大输出，开/关第二轮 executor 请求估算 token 对比，要求差值 > 5 000） |
| 压缩校验不过 → 升级云端并留痕 | `m2.rs::contract_failure_escalates_to_the_next_profile_and_is_recorded`（本地丢钉住项 → 升级 `cloud-compactor` → `escalated_to` 记录 + stats 标 `is_local=false`） |
| 用量台账按角色/本地占比 | `wc-store/src/usage.rs` 3 项 + `http.rs::usage_endpoint_reports_role_rows_and_local_share_after_a_run`（`is_local=true`、`local_percent=100`、token 数与 mock 一致） |

## 与计划的偏差（记录在案）

1. **Bedrock 用 API key（Bearer）而非 SigV4**：SigV4 签名链（canonical request + HMAC 派生）在没有 AWS 凭据的环境里不可测，先按 Bedrock API key 实现并保留同一套 Converse body/event-stream 解析；换 SigV4 只需在 `BedrockProvider::stream` 的请求构造函数里加签名头（注释已标位置）。
2. **AWS event-stream 帧未校验 CRC**：只按 `total_len`/`headers_len` 切帧；CRC 失败在本地不会造成解析错位，留作后续加固。
3. **`planner` 是最小版**：只产出 `{objective, steps[{title, detail, acceptance}]}` 并做「非空/至少一步/截断到上限」校验，**没有**依赖图、`Acceptance` 枚举与落库（M3 的 PlanManager 接手）；通道暂时发 `plan.revised(draft=true)` 占位。
4. **三个管理器视图只接了 Execution**：`ContextView` 与压缩器已按 `ManagerKind` 参数化并有阈值一致的测试，但 Plan/Evaluation 两个管理器的实际调用方在 M3 才存在，所以它们的压缩目前只有单测覆盖。
5. **`context_compactions` 表未写入**：压缩结果目前只进通道事件（含 tokens/chunks/degraded/escalated_to），DB 行留给 M3 与证据/评估一起落。
6. **`usage_ledger.profile_id` 记 NULL**：用量入账只带 role/model/is_local/cost，未回填 profile id（需要在 `AgentStore::record_usage` 里多带一个 id，M3 顺手补）。
7. **`is_local` 口径**：本地 = `base_url` 回环或 `preset ∈ {ollama, llama_cpp, lmstudio}`（与 `ModelProfile::is_local` 一致），用量表里存快照位 `is_local`（迁移 0002）。
8. **价格表是示例值**：`catalog.rs` 内 8 个条目的价格标注为参考单价（USD/1M tokens），`qwen3-coder` 故意未定价以验证「未定价 → cost 为 NULL」路径；真实价格需要用户按目录文件覆盖（外部目录文件留 M6）。
9. **前端 markdown 高亮/虚拟滚动/快捷键** 仍在 M6；角色页的 fallbacks 用「逗号分隔输入」而不是多选+拖拽排序（够用但不够好看）。
10. **`digest` 未绑定时**：`Role::Digest` 的降级链会兜底到 executor，所以「未绑 digest」时 `has_role(Digest)` 仍为 true，digest 会打到 executor 上——测试 `missing_digest_role_falls_back_to_original` 只断言「原文不丢」。M3/M4 应把「辅助角色未显式绑定就视为关闭」写进 `has_role` 语义（与 `is_explicitly_bound` 一起收口）。

## 下一步（M3 起点）

M3（乐观 9d / 现实 12d / 悲观 15d）：`plans/plan_nodes/evidence/tool_calls/evaluations/context_compactions` 仓储、PlanManager 与 EvaluationManager 落库（按 §3.6 同步顺序驱动）、确定性验收（Command/Artifact）经风险门、`judge` 角色（仅 Manual/prose + 证据引用校验）、证据原子落盘与 `evidence_id` 回填、`runs.checkpoint_json` 与 step 边界恢复、`/plan`、`/evidence`、`/runs/{id}/replay`、导出归档、前端计划面板与证据面板。

编码前先出 M3 任务清单并确认；开始前先跑 `scripts/backup.ps1`。
