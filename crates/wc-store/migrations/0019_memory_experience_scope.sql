-- 0019_memory_experience_scope：记忆体系收敛为经验层，关联资产/证据/授权范围
-- 结构化事实唯一事实源为 exploration_facts/edges/anchors；L3 记忆只存可复用经验并带锚点。
ALTER TABLE memory_entries ADD COLUMN asset_ids_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE memory_entries ADD COLUMN evidence_ids_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE memory_entries ADD COLUMN scope_key TEXT NOT NULL DEFAULT '';
ALTER TABLE memory_entries ADD COLUMN valid_until TEXT;
CREATE INDEX IF NOT EXISTS idx_memory_scope_key ON memory_entries(scope_key);
