---
name: verify-report
description: 复核与报告：请求重放/复测 → 覆盖率检查 → 生成报告
intents: 验证, 复核, 复测, 重放, 报告, 覆盖率, 汇总, 结论, 未覆盖
stages: verify, report
tool_chain: retest_context, request_replay, authz_diff, retest_result, finding_record, finding_update, finding_bind_evidence, coverage_report, list_untested_assets, report_render, task_overview
---

# 复核、覆盖与报告

## 步骤
1. 产出汇总：`task_overview` / `graph_overview` 查看态势、发现与未覆盖项。
2. 覆盖检查：`coverage_report`（无参数）与 `list_untested_assets`，明确未覆盖资产及原因。
3. 针对每个 finding 复核：
   - `retest_context { finding_id }` 拉取复测上下文；
   - `request_replay { url, method, headers, body }` 重放并对比基线；
   - 越权类用 `authz_diff` 交叉验证；
   - `retest_result { finding_id, verdict, summary, evidence_ids }` 记录复测结论（写入 `fix_status`，不改变漏洞真实性核验状态 `verification_status`）。
4. 补充/更新发现：`finding_record`、`finding_update`、`finding_bind_evidence` 确保每个发现都有证据绑定。
5. 渲染报告：`report_render { title, out_path, finding_ids }`；回答中给出发现摘要、证据与未覆盖项。

## 规则
- 报告中的每条发现必须能追溯到证据 ID（必要时 `evidence_get` 复核原文）。
- 未验证的推测不得写成已确认漏洞；标注为待复核或 negative。
- 复测发现已修复时更新发现状态，不删除历史证据。

## 停止条件
覆盖检查完成、发现状态与证据绑定一致、报告已生成。
