# M3 验证记录（0.4.0 净切后现状）

> 0.4.0 已物理删除旧评估节点、check 节点、goal 评估与重规划（见 `docs/development-plan.md`）。
> 当前 M3 相关行为以下述测试为准：

| 能力 | 实现与验证 |
| --- | --- |
| 纯 work 计划执行、无评估事件 | `crates/wc-agent/tests/m3.rs::pure_work_plan_runs_nodes_without_eval_events`：planner 1 次 → 单 work 节点执行 → `completed`；通道有 `task.created`/`instruction.issued`/`task.status`/`execution.summary`，无评估结果/目标结果/重规划事件 |
| 节点失败与下游跳过 | `failed_node_marks_run_failed_and_skips_dependents_without_replan`：T1 失败 → T2 `skipped`，run `failed`，planner 只调 1 次，无自动重规划 |
| 检查点恢复 | `resume_skips_completed_nodes_and_runs_only_the_remaining_one`：T1 done 不重放，只执行 T2，保留攻击意图/资产锚定渲染 |
|  planners 严格 schema | `plan.rs::legacy_kind_and_acceptance_fields_are_rejected` + `m3.rs::old_plan_schema_with_check_nodes_is_rejected` |
| 规划上下文锚定 | `planner_anchors_intent_and_assets_from_session_context`：资产/未覆盖/发现/事实/子代理摘要进入 planner 背景，任务指令与执行器 system prompt 带资产图例与关键情报 |
| 规划失败不执行 | `planner_failure_fails_run_without_executing_and_next_run_replans` |
| 白板 finding 入图 | `board_finding_add_syncs_exploration_fact` |
| 高风险工具人工审批 | `human_approved_high_risk_tool_executes_despite_ceiling` |
| 存储契约 | `wc-store/src/plans.rs`（重存保留起止时间、重试清 `finished_at`、节点不存在 NotFound、`rowid DESC` 取最新）、`evidence.rs`（去重主表 + 多条 link 跨 run 可见、GC 按 link 判定、`.tmp*` 保护）、`migrations.rs`（0017 后旧表/旧列已删、索引存在） |
