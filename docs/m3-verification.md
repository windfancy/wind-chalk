# M3 交付与验证记录

> 里程碑：M3 —— 计划-验收-证据闭环 + 检查点恢复 + 导出与回放（§10）
> 完成时间：2026-12-20｜二进制版本：`wind-chalk 0.0.1`｜schema：v2（M3 用现有表，未新增迁移）
> 前置备份：`E:\github\wind-chalk-backups\wind-chalk-2026-12-20-1114.zip`

## 交付物清单（按 §10 M3 五条 + DoD）

| 计划条目 | 落地位置 | 状态 |
|---|---|---|
| **① `wc-store`：计划/节点/证据/评估/压缩/检查点仓储** | `crates/wc-store/src/plans.rs`（`plans`+`plan_nodes` 保存/状态/读回/按 run 取计划、`evaluations`、`context_compactions`、`runs.checkpoint_json`）、`evidence.rs`（内容寻址落盘 + 同会话同内容去重 + `ref_count` + `attach_tool_evidence`） | ✅ |
| **② `wc-agent`：PlanManager / EvaluationManager 落地** | `plan.rs`（`NodeKind`/`NodeStatus`/`Acceptance` 四形态/`parse_plan` 校验：唯一键、依赖存在、无环、check 必须有可判定验收、`topo_order` 与调度助手）、`evaluate.rs`（`Command`/`Artifact` 确定性验收、`Manual` 走 judge）、`runner.rs` 计划路径（`setup_plan` + `execute_plan` + `run_node_turns`） | ✅ |
| 确定性验收经风险门 + judge 仅 Manual/prose + 证据引用校验 + 失败保持未验证 | `evaluate.rs`：命令走 `ToolRegistry::call`（同一风险上限）；judge 必须**显式绑定** `judge` 角色；`evidence_refs` 必须全部在本次运行证据表里，否则 `passed=false`；judge/风险门/超时/`Deferred` 一律 `verified=false` | ✅ |
| **③ 工具结果写证据 + `evidence_id` 回填；压缩落 `context_compactions`** | 验收评估产出的证据经 `AgentStore::save_evidence` 落盘并把 id 回填进 `verdict.evidence_refs`；`record_compaction_row` 对三个管理器都写表；`attach_tool_evidence` 已具备（工具输出写证据在 M4 与截断/边界一起接） | ✅ / ⚠️ 见偏差 2 |
| **④ `wc-server`：`/plan`、`/evidence`、`/evidence/{id}/raw`、`/runs/{id}/replay`、`POST /export`、`/exports/{name}`、`/compactions`** | `crates/wc-server/src/m3.rs`；`resume` 会读最近检查点里的 `plan_id` 传给运行 | ✅ |
| **⑤ 前端：计划面板、证据面板与原文、导出、通道跳转** | `web/js/views/plan.js`（节点状态/验收/judge 结论/尝试次数 + 验收记录 + 证据列表与原文链接 + 导出 zip）、`chat.js` 头部「计划/证据」入口、`channel.js` 每条消息可跳证据 / 按 `task_id` 过滤 | ✅ |
| **DoD 逐项** | 见下表 | ✅ |

## DoD 逐项对照

| DoD | 证据 |
|---|---|
| 目标运行生成计划并推进节点 | `tests/m3.rs::goal_run_advances_nodes_and_binds_evidence_to_the_verdict`：planner 1 次 → T1（executor 2 轮）→ C1（check 直接验收，不调 executor）→ `completed`；通道含 2×`task.created`、2×`instruction.issued`、`task.status` ≥4、`evaluation.result`、`goal.outcome(met)` |
| check 节点执行验收 → 证据落盘（哈希一致） | 同上：证据 `kind=artifact`、`bytes=11`、`verdict.evidence_refs=[ev_1]`；`wc-store/src/evidence.rs` 4 个用例覆盖 SHA-256 文件名、去重与 `ref_count`、按 run 取 id、回填 `tool_calls.evidence_id` |
| judge 无有效证据引用时不得通过 | `tests/m3.rs::manual_acceptance_judged_by_cloud_needs_real_evidence_refs`（judge 编造 `ev_fake` → 两次尝试都 `passed=false`，理由「不存在的证据」）＋ `evaluate.rs` 单测（编造引用 / 声称通过但无引用 / 未绑定 judge / `Deferred` 不自证） |
| 三个管理器各自超阈值时各自压缩并各发一条 `context.compaction.done`，阈值一致 | 计划路径里三个管理器各过一次判定并写 `context_compactions`（`tests/m3.rs` 断言 `managers` 含 `plan/execution/eval` 且 `threshold` 唯一 = 25 600）；`tests/m2.rs` 另有「同一 `request_tokens` 下三个视图阈值一致」 |
| 中断后恢复从当前节点继续（不重放已完成副作用） | `tests/m3.rs::resume_skips_completed_nodes_and_runs_only_the_remaining_one`：预置 T1=done/T2=pending + `resume_plan_id` → executor 只被调 1 次、只发 1 条 `instruction.issued`（T2）、出现 `resume_from_checkpoint` notice；`running` 节点恢复时按 pending 重跑 |
| 导出 zip 含 transcript/plan/证据清单/通道日志 | `http.rs::plan_evidence_export_and_replay_work_after_a_planned_run`：`POST /export` 返回 `application/zip`、以 `PK` 开头、内含 `manifest.json`、并在 `data/exports/` 落一份 |
| 单测覆盖计划校验、验收证据绑定、恢复逻辑、`corr_id` 因果链 | `plan.rs` 11 项（重复键/缺失依赖/自指/环/check 无验收/超上限/`id` 别名）；`evaluate.rs` 11 项；`m3.rs` 6 项；`corr_id` 串联见 M0/M1 已有测试 + 本轮 `http.rs` 通道过滤用例 |

## 关键实现决定

| 主题 | 做法 | 位置 |
|---|---|---|
| 计划 JSON 形态 | planner 产出 `{objective, analysis, nodes[{id,title,kind,depends_on,tool_hint,acceptance}]}`；`id` 用 `#[serde(alias)]` 兼容；`kind` 缺省 `work`、`expect_exit` 缺省 0 | `plan.rs`、`planner.rs` |
| 计划校验不过怎么办 | 校验器交给 `ModelRuntime::complete_json_validated`，把「校验失败」当成坏 JSON → 修复重试 1 次 → 再失败按角色链升级 | `wc-llm/runtime.rs`、`planner.rs` |
| 节点推进顺序 | 依赖全部 `done` 且自身 `pending` 的节点按计划顺序取第一个；`check` 节点不调 executor，直接跑验收 | `plan.rs::first_ready`、`runner.rs::execute_plan` |
| 节点失败处理 | 最多 2 次尝试（`MAX_NODE_ATTEMPTS`）：第 1 次失败发 `eval.feedback{target:plan}` 并把节点打回 `pending` 重试；第 2 次失败标 `failed` → `goal.outcome(unmet)` → run `failed` | `runner.rs::execute_plan` |
| `work` 节点无验收 | 以「模型不再调用工具」为完成信号，判定记为 `passed=true, source=deterministic`（理由写明无验收定义） | 同上 |
| 证据去重 | 同 `(session_id, sha256, kind)` 复用行并 `ref_count += 1`（文件只存一份）；不同类型/会话分开存 | `wc-store/src/evidence.rs` |
| 证据原文接口 | `GET /api/evidence/{id}/raw` 只允许 `evidence/` 下的相对路径，二次校验 `..` | `wc-server/src/m3.rs` |
| 导出 | zip（`manifest.json` / `transcript.md` / `plan.json` / `channel.jsonl` / `evaluations.json`）；不包含密钥与 `config_kv`；同时落盘 `data/exports/<session>-<ts>.zip` | 同上 |
| 检查点 | 节点状态变化后写 `runs.checkpoint_json = {plan_id, revision, completed[], current, turns}`；`POST /resume` 读最近检查点的 `plan_id` 作为 `resume_plan_id` | `runner.rs`、`api.rs::resume_session` |

## 验证路径（可复跑）

```powershell
cd E:\github\wind-chalk
./scripts/verify.ps1 -Quick
cargo build --release
./scripts/smoke.ps1
```

### 实测结果（2026-12-20）

- `cargo fmt --all -- --check` / `cargo clippy --workspace --all-targets -- -D warnings`：通过
- `cargo test --workspace`：**361 项通过**
  （wc-core 57、wc-store 71、wc-llm 65、wc-tools 36、wc-channel 8、wc-agent 45 单元 + 12 runner + 10 m2 + 6 m3、wc-server 5 单元 + 30 HTTP、wind-chalk 17、architecture 10）
- `cargo build --release`：通过
- `scripts/smoke.ps1`（release 二进制）：**36 项全部 PASS**，M3 新增 6 项——`plan endpoint reachable (empty before any plan)`、
  `evidence endpoint reachable`、`unknown evidence is 404`、`unknown run replay is 404`、
  `export returns a zip archive (PK)`、`export file saved in data/exports`
- `node --check`：`web/js` 全部通过（12 个文件）

## 与计划的偏差（记录在案）

1. **工具输出证据尚未在工具调用时写入**：M3 把「验收产出证据 + 回填 verdict」打通了，但把每次工具输出都落证据库要等 M4（与截断、不可信输出边界一起做，否则每轮工具输出都写文件会把磁盘打爆）。`tool_calls.evidence_id` 接口（`attach_tool_evidence`）已就绪，接上即可。
2. **`judge` 只覆盖 `Manual`**：`Deferred` 保持未验证、`Command/Artifact` 走确定性；`judge` 未显式绑定时视作不可用（`verified=false`）。
3. **计划重规划（`plan.revised` 的 revision > 0）未实现**：节点重试用的是同一份计划（`revision` 固定 0）；「根据评估反馈重新规划」留到 M4/M5（当前以 `eval.feedback` + 同节点重试代替）。
4. **检查点粒度是「节点」**：节点内已完成的工具调用不单独 checkpoint（`running` 节点恢复时整节点重跑）；这满足「不重放**已完成节点**的副作用」，但节点内的重复调用可能发生（§3.4 原本的「step 边界」是更细的粒度，留待 M4 与审批/恢复语义一起细化）。
5. **导出的证据正文是可选的**：当前 zip 只含证据**清单**（id/sha256/bytes/kind/meta）+ `plan.json`，不含证据二进制（计划 §6.2 的 `include_evidence` 开关留 M6）。
6. **`evaluations` 在无验收的 work 节点上不写行**：只发 `task.status(done)` 与 `verdict_json`；有验收的节点（check 或带 acceptance 的 work）才写 `evaluations` + 发 `evaluation.result`。
7. **`Plan/Evaluation` 两个管理器的上下文视图是「每节点一次判定」**：文本是计划概览 / 验收记录摘要，正常运行都远低于阈值（事件为 `context.compaction.skipped`）；超阈值时才会真压。它们不是独立长对话 transcript（那是 M4 若有 planner 轮次积累时再补）。
8. **`/api/channel/search`、`/api/catalog/models`、`/api/logs`、`/api/trust`、`/api/auth/sessions` 等 §7.2 列表里的接口尚未实现**：按里程碑归入 M4/M5/M6。
9. **前端计划面板是只读视图**：不支持手动重跑/跳过节点（M4 的审批与人工介入再补）；证据原文在新标签打开（不内嵌渲染）。
10. **M3 未新增迁移**：所有表在 `0001_init` 已建好（M0 就按 §6.1 全量建表），M3 只是首次写入这些表。

## 下一步（M4 起点）

M4（乐观 6d / 现实 8d / 悲观 10d）：审批规则（string/regex/argv 前缀）+ 求值顺序 + 参数规范化与哈希 + 会话授权键 `(tool, scope_key)` + 超时拒绝；风险门与审批事件上通道 + 前端审批/提问卡片；运行级预算（tokens/turns + wrap-up + 重启恢复）；循环检测（同签名同结果阈值 → 提示/paused/fail）；不可信输出 nonce 包裹；工具输出写证据 + 截断统一；项目信任门（`/api/trust` + `.wind-chalk/` 配置校验）；非回环登录限速/Argon2id/会话 TTL/安全头强化 + API token 生效；`escalation.target`（pause / cloud_executor）。

编码前先出 M4 任务清单并确认；开始前先跑 `scripts/backup.ps1`。
