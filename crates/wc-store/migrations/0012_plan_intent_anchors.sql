-- 0012_plan_intent_anchors：计划节点攻击意图与资产锚定 + 计划授权范围快照
ALTER TABLE plans ADD COLUMN scope_snapshot_json TEXT;
ALTER TABLE plan_nodes ADD COLUMN intent_json TEXT;
ALTER TABLE plan_nodes ADD COLUMN asset_ids_json TEXT;
