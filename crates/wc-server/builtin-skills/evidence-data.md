---
name: evidence-data
description: 数据底座使用：证据回读、资产/事实登记、白板与流量记录
intents: 证据, 资产, 事实, 记录, 白板, 流量, 回读, 检索证据, 图谱
stages: support, verify, report
tool_chain: evidence_search, evidence_get, asset_upsert, asset_query, record_fact, graph_overview, node_detail, traffic_capture, traffic_search, traffic_get, finding_record
---

# 证据与数据底座

## 步骤
1. 找证据：`evidence_search { q, tool }` → `evidence_get { id, offset, limit }` 分段回读原文。
2. 资产：`asset_upsert { assets }` 登记/刷新；`asset_query { q, kind }` 查询（支持 `type:value` DSL）。
3. 情报：`record_fact { content, kind, fact_type, asset_ids, evidence_ids, node_key }`；已否定方向用 `kind: "negative"`。
4. 态势：`graph_overview`、`node_detail { node_key | fact_id }`、`task_overview`。
5. 流量：`traffic_capture { action }` 记录，`traffic_search` 检索，`traffic_get` 回读详情。
6. 发现与证据用 `finding_bind_evidence { id, evidence_ids }` 绑定。

## 规则
- 工具输出可能被截断；需要完整内容时按 evidence_id / traffic_id 回读，不要重复执行原探测。
- 事实与否定结论要写清依据与证据 ID，便于其他节点与子代理复用。
