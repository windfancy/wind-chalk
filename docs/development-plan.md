# wind-chalk 架构与设计概览

> 历史里程碑记录（M0–M7）见 `docs/m0-verification.md` … `docs/m7-verification.md` 与 `docs/v0.2.0-verification.md`。
> 0.4.0 起采用**纯 work 计划执行**模型（见「计划执行」一节），旧计划评估/重规划设计已整体移除。

## 1. 产品定位

本地运行的 Web 多模型任务智能体：Rust 单体后端（REST + SSE + 零构建 ES Modules 前端 + SQLite），
单二进制启动；默认 `127.0.0.1:8888` 回环免登录。主场景是**授权范围内的安全测试**与通用本地工程任务。
详见 `docs/positioning.md`。

## 2. Crate 架构与依赖方向

| crate | 职责 |
| --- | --- |
| `wc-core` | 领域基础类型：错误码/API 信封、角色、通道枚举与已知 kind、设置注册表、脱敏、配置、时钟、ID |
| `wc-channel` | 通道总线（`ChannelBus`）、写入线程（`ChannelWriter`）与持久化接口 |
| `wc-store` | SQLite 迁移（当前 schema v17）、仓储、证据内容寻址、加密（`SecretBox`）、锁 |
| `wc-llm` | Provider 抽象与四协议实现（OpenAI/Anthropic/Bedrock/Google）、SSE、`ModelRuntime`、用量统计 |
| `wc-tools` | 内置工具、风险档、审批门 `Gate`、`TargetScope`、限速、CLI/MCP/自定义工具、安全测试工具集、子进程树回收（Job Object） |
| `wc-agent` | 执行器循环、计划解析/调度、上下文压缩、digest、记忆抽取、子代理编排、工具消息配对清洗 |
| `wc-server` | Axum 路由、SSE、鉴权/来源守卫、审批与问答登记表、approver 自动审批/审核、通知、配置体检、工具环境 `ToolEnv` |
| 根 crate | `wind-chalk` 二进制：CLI（serve/doctor/migrate/token/gc/export/import/logs）与启动装配 |

依赖方向（`tests/architecture.rs` 校验）：`wc-core` ← 所有 crate；`wc-store` 不依赖 `wc-agent`/`wc-server`/`wc-tools`；
`wc-tools` 不依赖 `wc-agent`/`wc-server`/`wc-store`；`wc-agent` 不依赖 `wc-server`；`wc-llm` 不依赖上层业务 crate。
业务/安全域逻辑放在工具与插件层，宿主只提供通用编排、存储、审批与解析能力。

## 3. 计划执行（0.4.0 净切后）

- Planner 只产出纯 `work` 节点（`key/title/depends_on/tool_hint/intent/asset_ids`），`MAX_PLAN_NODES = 20`，
  `PlanNode` 使用 `deny_unknown_fields` 严格拒绝旧 `kind`/`acceptance` 字段。
- 节点终态直接由执行结果决定：`Done`（正常结束）/ `Failed`（模型/工具/子代理错误）；`Skipped`（依赖失败/跳过、
  预算耗尽/超时/取消）；`ready_nodes` 要求依赖全部 `Done`，下游失败/跳过沿依赖传播。
- 单节点失败不阻塞无依赖兄弟节点；全部节点终态后发 `execution.summary` 并落计划终态：有 `Failed` → run `failed`，
  否则 `completed`；`budget_exhausted`/`cancelled`/`paused` 优先，未执行节点标 `Skipped`。
- 不保留评估节点、目标评估、自动/手动重规划与独立的评估角色；旧数据由迁移 0017 一次性清除。
- 子代理预派发：spawn 成功立即把节点置 `Running`，所有退出路径 `cleanup_prefetched` 取消并回收，杜绝孤儿。
- 恢复：`resume_plan_id` 校验计划属于当前会话树；检查点记录 completed/failed/current/turns，已完成节点不重放。

## 4. 数据模型要点（schema v17）

- `evidence`（内容主表：id/session_id/kind/sha256/path/size/mime/created_at）+ `evidence_links`
  （每次产出追加一条 link，含 session/run/tool_call/node_key）+ `finding_evidence`（finding ↔ evidence 真外键）。
- `tool_calls`：内部 ULID `id` 主键 + 普通列 `call_id`；开始写 `running`，结束按内部 id 更新终态。
- `board_findings` + `finding_reviews` + `finding_verifications`（含 `fix_status` 独立列）；
  审核状态 `unverified/needs_retest/verified/false_positive`，修复复测 `fix_status` 独立于真实性核验。
- 运行互斥：`sessions.active_run_id` + `runs` 终态防回写；启动 `recover_interrupted_runs` 清理僵尸状态。
- 迁移必须开 `PRAGMA foreign_keys=ON` 从 0001 跑到最新版通过且 `foreign_key_check` 为空。

## 5. 设置项

设置注册表在 `crates/wc-core/src/settings.rs`，完整列表与说明见 `docs/configuration.md`。
新增设置键需同时更新：注册表 + `docs/configuration.md`；安全/预算/超时类参数一律走设置而不是硬编码。
