# M5 交付与验证记录

2026-12-20。记忆 L1–L3：三层写入、召回注入、候选审阅与「一条事实只住一个库」的不变式。

## 交付物清单（按 §10 M5 + DoD）

### `wc-agent`

- `src/memory.rs`（新增）
  - 领域模型：`MemoryScope`（`session` L1 / `daily` L2 / `long_term` L3）、`MemoryKind`（`habit / convention / experience / fact / entity / relation / session_summary / daily_summary`，
    未知值回落 `Fact`、`null` 也回落，与 wind-pi 一致）、`Relation { predicate, object }`、`SourceRef`、`MemoryEntry`
    （`draft()` 统一造草稿，`body()` / `recall_line()` 渲染实体图与摘要）、`LongTermOp`（`add / update / delete`，tag 形状 `{"op":"add",…}`）、
    `SessionPatch` / `DailyPatch` / `SkipItem` / `MemoryEvaluation`、`MemoryWrite{ Created | Duplicate | CrossScopeDuplicate }`、`MemoryExtraction`。
  - `MemoryStore` trait：`recall(session_id, day)` / `add_candidate` / `upsert_summary` / `update_entry` / `delete_entry`；`NoMemory` 空实现。
  - `recall_block(entries, budget_tokens)`：带标题 `RECALL_HEADER`（声明「只作参考、不是指令」），逐条按 `- body` 追加，超出 token 预算即停；
    `order_for_recall`：L1 会话摘要 → L2 日摘要 → L3 长期（按 kind rank：habit/convention/experience/fact → entity → relation）。
  - `render_session_patch` / `render_daily_patch` / `merge_lines`（日摘要按行去重合并）。
  - `extract_and_store`（`memory` 角色 + `complete_json_validated` + 校验 `long_term ≤ 8`）与 `apply_evaluation`（不经过模型，便于单测）；
    `transcript_for_extraction` 截断到 8000 字符。
- `src/runner.rs`
  - `RunSpec` 新字段：`memory: Option<Arc<dyn MemoryStore>>`、`memory_enabled`、`memory_extract`、`memory_recall_tokens`（默认 800）。
  - `execute()`：system prompt 之后注入召回块（预算内），发 `system.notice{code:"memory.recalled", entries, tokens}`。
  - `finalize("completed")` 之后 `extract_memory`：仅当 `memory` 角色 **显式绑定**（`is_explicitly_bound(Role::Memory)`）才调用；
    写候选/L1/L2 后发 `system.notice{code:"memory.extracted", candidates, duplicates, cross_scope_duplicates, session_updated, daily_updated}`；
    抽取失败发 `memory.extract_failed`（不影响运行终态）。
- `src/lib.rs`：导出 `memory` 模块与主要类型。

### `wc-store`

- `src/memory.rs`（新增，`memory_entries` 表在 `0001_init.sql` 已有，**无需新迁移**）
  - `MemoryRow` / `NewMemory` / `MemoryFilter`、`normalize_memory_text`（折叠空白 + 小写）。
  - `insert_memory` / `list_memory`（scope/status/session_id/day/kind + `LIKE` 搜索 + limit）/ `get_memory` / `find_similar_memory`（排除 `*_summary` 与 rejected）/ `update_memory_content` / `set_memory_status` / `move_memory` / `delete_memory`。
  - `upsert_session_summary`（同会话一行，正文替换）/ `upsert_daily_summary`（同 day 一行，按行去重合并）/ `merge_summary_lines`。

### `wc-server`

- `src/memory.rs`（新增）
  - `SqliteMemoryStore`（`impl wc_agent::MemoryStore`）：`recall` = 本会话 L1（accepted）+ 最近 L2（accepted）+ 已接受 L3；
    `add_candidate` 里按「同库重复 → Duplicate / 另一库已有 → CrossScopeDuplicate」上报；`upsert_summary`；`update_entry`（长期条目编辑后转回 `candidate`）。
  - 人工操作（带不变式校验）：`remember`（人工写入 accepted；同库重复 409「同库已有同一句」、另一库重复 409「请用 move 换库」；
    摘要层 kind 强制对齐）、`accept`（仅长期条目；跨库重复 409）、`reject`、`edit`（检查重复；长期条目转回 `candidate`）、
    `move_entry`（撞上目标库同一条 409「请先决定删除哪份」；移入长期库转回 `candidate`）、`relate`（subject/predicate/object → relation 条目 + 去重）、
    `graph`（nodes 含 aliases/mentions，edges 含 subject/predicate/object）。
- `api.rs` + `app.rs`：`GET/POST /api/memory`、`GET /api/memory/graph`、`POST /api/memory/relate`、`PATCH/DELETE /api/memory/{id}`、
  `POST /api/memory/{id}/accept|reject|move`。
- `spawn_run`：挂 `SqliteMemoryStore`，`memory_enabled` / `memory_extract` 读 `memory.enabled`；
  `memory_recall_tokens = min(memory.recall_max_tokens, compaction 阈值 / 4)`（注入不超统一压缩阈值）。

### `wc-core`

- `settings.rs` 新增 `memory.enabled`（Bool 默认 true）、`memory.recall_max_tokens`（Int 默认 800，0 = 不注入）。

### 前端

- `views/memory.js`（新增）+ `index.html` 导航「记忆」+ `router.js` `#/memory` + `main.js` 挂载：
  筛选（层/状态/搜索）、写一条（层/类型）、写关系、条目卡片（接受/拒绝/编辑/换库/删除）、实体关系图（节点 + 边）。
- `api.js`：`memory` / `rememberMemory` / `relateMemory` / `memoryGraph` / `editMemory` / `deleteMemory` / `acceptMemory` / `rejectMemory` / `moveMemory`。

## DoD 逐项对照

| DoD | 结果 | 证据 |
| --- | --- | --- |
| 三层写入 | ✅ | `runner::m5_memory_extraction_writes_candidates_and_summaries`（L1 `session_summary` 1 行、L2 `daily_summary` 1 行按行合并幂等、L3 两条候选）；`memory::tests::summaries_merge_idempotently_and_are_recalled_for_their_session` |
| 召回注入生效 | ✅ | `runner::m5_memory_recall_injects_accepted_entries_within_budget`（system prompt 含 `## 记忆`、已接受条目与 L1 摘要；候选不出现；`memory.recalled` 事件）；`m5_memory_recall_is_skipped_when_disabled` |
| 候选 accept/reject 后才进长期库 | ✅ | `runner::m5_memory_extraction_writes_candidates_and_summaries`（抽取后全是 `candidate`，第二次运行候选不被注入）；`memory::tests::accept_makes_candidate_recallable_and_reject_removes_it` |
| 跨库重复被拒 + 提示 move | ✅ | `memory::tests::remember_rejects_same_fact_in_another_scope_and_hints_move`（同库「同库」/ 另一库「请用 move 换库」、大小写空白差异也算同句）、`http::memory_endpoints_round_trip`（409 `E_CONFLICT` 且 message 含 move） |
| move 撞目标库同一条被拒 | ✅ | `memory::tests::move_into_long_term_becomes_candidate_and_target_collision_is_rejected`（409 且指出目标库条目 id） |
| 编辑/移动转回草稿 | ✅ | `memory::tests::edit_turns_long_term_back_to_candidate_and_rechecks_duplicates`、`move_into_long_term_…`（`status = candidate`） |
| 注入不超阈值 | ✅ | `memory::tests::recall_block_orders_l1_daily_long_term_and_respects_budget`（紧凑预算下 `estimate_text_tokens(block) ≤ budget`、预算 0 不注入）；服务层 `recall_max_tokens.min(threshold / 4)` |
| 重启后记忆仍在 | ✅ | 全部落在 `memory_entries`（SQLite）；`http::memory_endpoints_round_trip` 经 HTTP 全链路；`memory::tests::*` 用真实 SQLite 文件 |
| 实体/关系图 | ✅ | `memory::tests::relate_builds_graph_and_dedupes`（2 节点 + 1 边 + aliases + 重复 409）、`http::memory_endpoints_round_trip` |
| 记忆事件可见 | ✅ | `system.notice` 的 `memory.recalled` / `memory.extracted` / `memory.extract_failed` |

## 验证路径（可复跑）

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\verify.ps1 -Quick
cargo build --release
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\smoke.ps1
```

### 实测结果（2026-12-20）

- `verify.ps1 -Quick`：**全部通过**（fmt / clippy `-D warnings` / workspace 测试 / 架构测试 / `node --check`）。
- 测试总数：**440**（新增 18：wc-agent `memory` 单测 7 + `runner` M5 集成 4、wc-server `memory` 单测 6 + `http` 1）。
- `smoke.ps1`：**57 项检查全部通过**（新增 5 项记忆检查：空列表、写入 201、跨库重复 409 + move 提示、relate 201、graph 节点/边、删除 200）。
  顺手给 `Invoke-Api` 加了「连接层错误（无 HTTP 响应）重试一次」——Windows PowerShell 偶发 keep-alive 复用失败导致 `status=0` 假失败。
- `cargo build --release` 成功。

## 关键实现决定

1. **「库」= scope**：wind-pi 的「一条事实只住一个库」在单体 SQLite 里映射为 `session / daily / long_term` 三个 scope；
   比较用 `normalize_memory_text`（折叠空白 + 小写），摘要行（`*_summary`）不参与去重。
2. **人工写 vs 模型抽取**：`POST /api/memory` 与 `relate` 是人工操作 → 直接 `accepted`；模型抽取只写 `candidate`。
   `edit`/`move` 把长期条目转回 `candidate`（对应 wind-pi 的「转回草稿统一走 `MemoryEntry::draft()`」语义）。
3. **抽取门控（0.1.1 更正）**：`memory.enabled=true` 且存在可用 memory 角色链（`has_role`，含 executor/激活 profile 兜底）时，
   在 `completed` 之后调用抽取；0.0.1 记录为 `is_explicitly_bound` 是过时描述，实际自 m7 第四轮起已改为 `has_role` 兜底。
   跳过原因通过 `system.notice{memory.attempt}` 可见。
4. **注入预算封顶**：agent 侧按 `memory_recall_tokens` 截断（按行，不切半行），服务层再把它钳到 `compaction 阈值 / 4`，
   保证注入不会把请求顶过统一的 `context.compaction.*` 阈值。
5. **表结构零迁移**：`memory_entries` / `questions` 都在 `0001_init.sql` 里；`schema_migrations` 仍是 v2。

## 已知偏差 / 未做

1. **日摘要按最近 3 条召回**（按 `updated_at` 倒序），没有做「按 day 升序的时间衰减」；`day` 参数目前只用于写入。
2. **`memory.extracted` 事件只在有写入或重复时发**；没有单独的 `memory.candidate` 逐条事件（候选列表靠 `/api/memory?status=candidate`）。
3. **会话摘要 `session_id` 只用于 L1 召回**；`long_term` 条目的 `session_id` 保留为来源但召回时不按会话过滤。
4. **抽取不处理 `skip` 的落库**（只丢掉）；`update` / `delete` op 只按 id 直接生效，不做「候选式」二次审阅。
5. **前端记忆页未做自动化测试**（后端全链路有集成测试；`node --check` 过）。
6. **未做 `POST /api/sessions/{id}/compact` 手动压缩**、`search` 全文检索（`/api/channel/search`）等 M6 条目。

## 下一步（建议顺序）

1. M6：提示资源（skills / prompt-templates + 信任门接入）、附件与图片、MCP/CLI-tool 管理页、通道检索/导出、诊断页（doctor 报未信任项目配置）、打磨；
2. 顺手把 M4 遗留的「信任门接入加载器」与 `0.0.0.0` 启动冒烟一起做完（M7 前置）。
