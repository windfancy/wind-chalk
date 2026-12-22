# 通道消息契约（附录 A）

共享数据通道是唯一的运行事实流：所有管理器只往通道写事件，SSE、数据通道面板、运行回放、导出都从同一份
`channel_messages` 投影（§3.5）。每条消息信封固定：

```json
{
  "seq": 12,                       // 会话内单调递增（通道消息与普通消息共用 sessions.next_seq）
  "session_id": "s_…",
  "run_id": "r_…",                 // 可为空（会话级事件）
  "channel": "execution",          // plan | execution | eval | context | system
  "kind": "tool.result",
  "actor": "execution_manager",    // 谁写的（用于审计与过滤）
  "task_id": null,                 // 计划节点 id 等
  "corr_id": null,                 // 同一次调用链路的关联 id（如 tool_call_id）
  "ts": 1766200000123,             // Unix 毫秒
  "payload": { }                   // ≤ 8 KiB（超出会被截断/替换）
}
```

登记过的 `(channel, kind)` 在 `wc_core::channel::KNOWN_KINDS` 里（未登记的 kind 允许发布，但会记告警）。

## plan（计划）

| kind | 关键 payload 字段 |
| --- | --- |
| `task.created` | `task_id`（节点 key）、`title`、`kind`（work/check/…）、`depends_on`、`acceptance`、`intent?`（攻击意图：hypothesis/vuln_class/verify_method/evidence_required/severity）、`asset_ids`（锚定资产 id 列表） |
| `task.status` | `task_id`、`status`（pending/running/done/failed/skipped/superseded）、`attempts`、`reason?`（如 `evaluation_failed` / `replanned` / `replanned_modify`） |
| `instruction.issued` | `task_id`、`text`（给 executor 的指令，含攻击意图与锚定资产） |
| `revised` | `plan_id`、`revision`、`reason?`、`gaps?`（重规划时的 gaps）、`changes?`（`{added,dropped,modified}`）、`scope_snapshot?`（规划时冻结的授权范围快照） |

## execution（执行）

| kind | 关键 payload 字段 |
| --- | --- |
| `tool.call` | `tool_call_id`、`tool_name`、`args_digest`、`risk` |
| `tool.result` | `tool_call_id`、`tool_name`、`status`（ok/failed/denied/timeout/cancelled）、`summary`、`truncated`、`duration_ms`、`error_code`、`evidence_id?`、`boundary_nonce?` |
| `subagent.spawned` | `subagent_id`、`child_session_id`、`task_id`、`name`、`role`、`depth`、`status`（发布到根会话通道；子代理运行细节在子会话通道） |
| `subagent.status` | `subagent_id`、`status`（queued/running）、`task_id` |
| `subagent.finished` | `subagent_id`、`child_session_id`、`task_id`、`status`（done/failed/cancelled）、`result_summary`、`error`、`turns`、`tokens` |
| `error` | `stage`、`category`、`retryable`、`code`、`message`（已脱敏） |
| `retry` | `stage`、`attempt`、`delay_ms` |
| `summary` | `text`（收尾摘要） |
| `approval.requested` | `approval_id`、`tool_call_id`、`tool_name`、`args`（完整参数）、`args_hash`、`risk`、`rule_hit?`、`scope_key`、`timeout_seconds` |
| `approval.resolved` | `approval_id`、`tool_call_id`、`decision`（allow_once/allow_session/deny）、`decided_by`（human/timeout/system/rule）、`rule_id?`、`reason?`、`args_hash?`、`scope_key?` |
| `question.asked` | `question_id`、`tool_call_id`、`prompt`（`{question, options?}`）、`expires_at_ms`、`timeout_seconds` |
| `question.answered` | `question_id`、`tool_call_id`、`status`（answered/timeout）、`answer?` |
| `delegate.started` / `delegate.done` | 子任务委派（预留；M8） |

## eval（评估）

| kind | 关键 payload 字段 |
| --- | --- |
| `evaluation.result` | `node_key`（或 acceptance id）、`verdict`（passed/failed/unverified）、`source`（deterministic/judge/manual）、`evidence_refs`、`reason` |
| `feedback` | `target`（plan/…）、`text`（给执行者的反馈） |
| `goal.outcome` | `outcome`（met/unmet）、`source`（deterministic/judge）、`reason`、`gaps`（未达成方向）、`evidence_refs`、`failed_nodes`、`criteria_checked`、`loops`（已执行的重规划轮数） |

## context（压缩）

| kind | 关键 payload 字段 |
| --- | --- |
| `compaction.started` | `manager`（plan/execution/eval）、`threshold`、`tokens_before`、`forced` |
| `compaction.done` | `manager`、`threshold`、`tokens_before`、`tokens_after`、`messages_before`、`messages_after`、`chunks`、`degraded`、`escalated_to?`、`fallbacks`、`reason`、`summary_preview` |
| `compaction.skipped` | 同上（`reason` 说明为何没压） |

## system（系统）

| kind | 关键 payload 字段 |
| --- | --- |
| `run.state` | `run_id`、`from`、`to`（running/completed/failed/cancelled/budget_exhausted/paused/interrupted）、`reason?` |
| `role.call` | `role`、`model`、`tokens`（input/output/cache_read）、`duration_ms`、`degraded`、`turn?` |
| `role.fallback` | `role`、`from`、`to`、`reason` |
| `notice` | `code`、`text`、`level`（info/warn/error）+ 按 code 附加字段（见下） |
| `error` | `code`、`message` |
| `done` | `outcome`、`turns`、`duration_ms`、`usage`（input/output/cache_read）、`error?` |

### `system.notice` 的常见 `code`

| code | 附加字段 | 含义 |
| --- | --- | --- |
| `budget_exhausted` | — | token 或轮次预算耗尽 |
| `loop_detected` | `signature` | 同签名同结果连续重复达到阈值 |
| `escalation` | `reason`（tool_args_failures）、`target`（pause/cloud_executor） | 触发升级条件并暂停 |
| `approval_args_changed` | — | 审批后参数变化（按拒绝处理） |
| `memory.recalled` | `entries`、`tokens` | 记忆召回注入 |
| `memory.extracted` | `candidates`、`duplicates`、`cross_scope_duplicates`、`session_updated`、`daily_updated` | memory 角色抽取结果（现在在 `system.done` 之前发出） |
| `memory.extract_failed` | — | 抽取失败（不影响运行终态） |
| `prompt.resources` | `skills`、`templates` | 提示资源注入 |
| `project_config_untrusted` | — | 项目目录含未信任 `.wind-chalk` 配置（不加载）或 MCP server 启动失败 |
| `attachment.placeholder` | — | 图片附件替为占位文本 |
| `ask_question_unavailable` | — | 旧版本遗留（M4 后已由真实问答通道替代） |

## SSE 投影

`GET /api/sessions/{id}/events` 把上述每条消息投影为一帧：`id: <seq>`、`event: <channel>.<kind>`、`data: <信封 JSON>`；
`Last-Event-ID` 用于断点续传。流式 token 增量是额外的不带 `id` 的帧（不落库）：
`data: {"kind":"text"|"thinking","delta":"…","turn":0,"run_id":"r_…"}`。

## 约束

1. `payload` 总量上限 8 KiB（超出会被 `wc-channel` 拒绝/截断）；证据/大文本只放 id 或摘要，正文进证据库。
2. 写入只能经 `wc-channel` 的写线程（唯一写者、事务内取号），任何 crate 不得直接写 `channel_messages`。
3. 通道是只追加日志：不允许更新/删除单条消息；会话删除时级联清掉。
4. 所有文本都经过 `wc_core::redact::scrub_secrets`（日志、错误、notice 里的文本）。
5. `seq` 与会话内普通消息共用 `sessions.next_seq`，因此通道消息与消息表在同一会话内全局有序。
