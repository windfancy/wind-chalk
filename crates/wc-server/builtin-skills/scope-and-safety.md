---
name: scope-and-safety
description: 授权范围与资产基线：探测前先确认 TargetScope、登记资产并记录态势
intents: 授权, 范围, scope, 靶标, 目标, 资产登记, 开始测试, 基线
stages: scope
tool_chain: scope_list, scope_add, asset_query, asset_upsert, task_overview, record_fact
---

# 授权范围与安全基线

任何主动探测前先完成本清单；未授权的目标一律不得探测、扫描或重放。

## 步骤
1. `scope_list`：读取当前会话生效的授权范围（host / url / 端口 / 路径 / 方法）。
2. 目标不在范围时：用 `scope_add { entries: [...], reason: "..." }` 追加并写明审计理由；高风险，可能触发审批，禁止绕过。
3. `asset_query` / `task_overview`：查看已有资产、已有发现与计划进度，避免重复探测。
4. 新目标用 `asset_upsert { assets: [...] }` 登记资产（domain/subdomain/ip/service/endpoint/app）。
5. 重要判断用 `record_fact` 记录（已确认 fact / 已否定 negative），避免后续节点重复无效方向。

## 决策规则
- 目标在范围内 → 进入对应阶段技能（端口/Web/漏洞/复核）。
- 目标不在范围内 → 只用 `scope_add` 或人工询问，**不要**改用 shell 绕过范围校验。
- 探测报 `ScopeViolation` → 先核对 `scope_list`，再决定 `scope_add` 或换范围内目标，不要换工具重试同一越界目标。

## 停止条件
范围确认、资产基线登记完成后，转入侦察或探测技能。
