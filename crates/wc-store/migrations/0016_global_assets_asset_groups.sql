-- 0016_global_assets_asset_groups：资产库全局化（与会话剥离）+ 资产组 + 会话绑定资产组
--
-- 迁移策略：
-- 1. 旧 `assets` 按 (kind,value) 合并为全局资产（存活行 = last_seen_at 最新者，id 保留）；
-- 2. asset_facts / exploration_anchors / exploration_edges / exploration_facts.asset_ids_json /
--    plan_nodes.asset_ids_json 中的旧资产 id 重映射到存活 id；
-- 3. 每个原本登记过资产的会话自动建一个「旧会话资产」组并绑定给该会话（旧数据保留可见）；
-- 4. 新增资产组（asset_groups / asset_group_members）、会话绑定（session_asset_groups）、
--    会话新发现自动授权（session_discovered_assets）。

-- ---------- 1. 合并映射（重建 assets 之前建立）
CREATE TEMP TABLE _asset_merge AS
SELECT a.id AS old_id,
       (SELECT b.id FROM assets b
         WHERE b.kind = a.kind AND b.value = a.value
         ORDER BY b.last_seen_at DESC, b.id DESC LIMIT 1) AS new_id
FROM assets a;

CREATE TEMP TABLE _legacy_session_assets AS
SELECT DISTINCT a.session_id AS session_id, m.new_id AS asset_id
FROM assets a
JOIN _asset_merge m ON m.old_id = a.id;

CREATE TEMP TABLE _legacy_sessions AS
SELECT DISTINCT session_id FROM assets;

CREATE TEMP TABLE _asset_facts_backup AS SELECT * FROM asset_facts;
DELETE FROM asset_facts;

-- ---------- 2. 重建全局 assets（去掉 session 维度唯一约束）
CREATE TABLE assets_global (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    value TEXT NOT NULL,
    label TEXT NOT NULL DEFAULT '',
    attributes_json TEXT,
    source_tool TEXT,
    evidence_id TEXT,
    created_session_id TEXT,
    first_seen_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL,
    UNIQUE(kind, value)
);

INSERT INTO assets_global (id, kind, value, label, attributes_json, source_tool,
                           evidence_id, created_session_id, first_seen_at, last_seen_at)
SELECT b.id,
       b.kind,
       b.value,
       COALESCE(
           NULLIF(b.label, ''),
           (SELECT c.label FROM assets c
             WHERE c.kind = b.kind AND c.value = b.value AND c.label != ''
             ORDER BY c.last_seen_at DESC, c.id DESC LIMIT 1),
           ''
       ),
       COALESCE(
           b.attributes_json,
           (SELECT c.attributes_json FROM assets c
             WHERE c.kind = b.kind AND c.value = b.value AND c.attributes_json IS NOT NULL
             ORDER BY c.last_seen_at DESC, c.id DESC LIMIT 1)
       ),
       COALESCE(
           b.source_tool,
           (SELECT c.source_tool FROM assets c
             WHERE c.kind = b.kind AND c.value = b.value AND c.source_tool IS NOT NULL
             ORDER BY c.last_seen_at DESC, c.id DESC LIMIT 1)
       ),
       COALESCE(
           b.evidence_id,
           (SELECT c.evidence_id FROM assets c
             WHERE c.kind = b.kind AND c.value = b.value AND c.evidence_id IS NOT NULL
             ORDER BY c.last_seen_at DESC, c.id DESC LIMIT 1)
       ),
       b.session_id,
       (SELECT MIN(c.first_seen_at) FROM assets c WHERE c.kind = b.kind AND c.value = b.value),
       (SELECT MAX(c.last_seen_at) FROM assets c WHERE c.kind = b.kind AND c.value = b.value)
FROM assets b
WHERE b.id = (
    SELECT c.id FROM assets c
     WHERE c.kind = b.kind AND c.value = b.value
     ORDER BY c.last_seen_at DESC, c.id DESC LIMIT 1
);

DROP TABLE assets;
ALTER TABLE assets_global RENAME TO assets;
CREATE INDEX idx_assets_kind ON assets(kind);

-- ---------- 3. 回填 asset_facts（重映射 + 去重）
INSERT OR IGNORE INTO asset_facts (id, session_id, asset_id, fact_type, value,
                                   evidence_id, source_tool, created_at)
SELECT f.id, f.session_id, COALESCE(m.new_id, f.asset_id), f.fact_type, f.value,
       f.evidence_id, f.source_tool, f.created_at
FROM _asset_facts_backup f
LEFT JOIN _asset_merge m ON m.old_id = f.asset_id
ORDER BY f.rowid;

DELETE FROM asset_facts
WHERE rowid NOT IN (
    SELECT MIN(rowid) FROM asset_facts
     GROUP BY asset_id, fact_type, value, COALESCE(evidence_id, '')
);

-- ---------- 4. 锚点 / 边 / JSON 数组引用重映射
UPDATE OR IGNORE exploration_anchors
SET asset_id = (SELECT m.new_id FROM _asset_merge m WHERE m.old_id = exploration_anchors.asset_id)
WHERE asset_id IN (SELECT old_id FROM _asset_merge WHERE old_id != new_id);
DELETE FROM exploration_anchors
WHERE asset_id IN (SELECT old_id FROM _asset_merge WHERE old_id != new_id);

UPDATE OR IGNORE exploration_edges
SET dst_id = (SELECT m.new_id FROM _asset_merge m WHERE m.old_id = exploration_edges.dst_id)
WHERE dst_type = 'asset'
  AND dst_id IN (SELECT old_id FROM _asset_merge WHERE old_id != new_id);
DELETE FROM exploration_edges
WHERE dst_type = 'asset'
  AND dst_id IN (SELECT old_id FROM _asset_merge WHERE old_id != new_id);

UPDATE exploration_facts
SET asset_ids_json = COALESCE((
    SELECT json_group_array(COALESCE(m.new_id, j.value))
    FROM json_each(exploration_facts.asset_ids_json) AS j
    LEFT JOIN _asset_merge m ON m.old_id = j.value
), '[]')
WHERE asset_ids_json IS NOT NULL
  AND json_valid(asset_ids_json)
  AND json_type(asset_ids_json) = 'array';

UPDATE plan_nodes
SET asset_ids_json = COALESCE((
    SELECT json_group_array(COALESCE(m.new_id, j.value))
    FROM json_each(plan_nodes.asset_ids_json) AS j
    LEFT JOIN _asset_merge m ON m.old_id = j.value
), '[]')
WHERE asset_ids_json IS NOT NULL
  AND json_valid(asset_ids_json)
  AND json_type(asset_ids_json) = 'array';

-- ---------- 5. 资产组 / 成员 / 会话绑定 / 会话发现授权
CREATE TABLE asset_groups (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    description TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE asset_group_members (
    group_id TEXT NOT NULL REFERENCES asset_groups(id) ON DELETE CASCADE,
    asset_id TEXT NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
    added_at TEXT NOT NULL,
    PRIMARY KEY (group_id, asset_id)
);
CREATE INDEX idx_asset_group_members_asset ON asset_group_members(asset_id);

CREATE TABLE session_asset_groups (
    session_id TEXT NOT NULL,
    group_id TEXT NOT NULL REFERENCES asset_groups(id) ON DELETE CASCADE,
    created_at TEXT NOT NULL,
    PRIMARY KEY (session_id, group_id)
);
CREATE INDEX idx_session_asset_groups_group ON session_asset_groups(group_id);

CREATE TABLE session_discovered_assets (
    session_id TEXT NOT NULL,
    asset_id TEXT NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
    discovered_at TEXT NOT NULL,
    PRIMARY KEY (session_id, asset_id)
);
CREATE INDEX idx_session_discovered_assets_asset ON session_discovered_assets(asset_id);

-- ---------- 6. 旧会话资产 → 自动建组并绑定（保留旧数据可见）
INSERT OR IGNORE INTO asset_groups (id, name, description, created_at, updated_at)
SELECT 'agroup_legacy_' || s.session_id,
       '旧会话资产 · '
           || COALESCE(
               NULLIF(TRIM((SELECT COALESCE(t.title, '') FROM sessions t WHERE t.id = s.session_id)), ''),
               s.session_id
           )
           || ' · ' || substr(s.session_id, -6),
       '迁移 0016 自动创建：原会话内登记的资产',
       strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
       strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
FROM _legacy_sessions s;

INSERT OR IGNORE INTO session_asset_groups (session_id, group_id, created_at)
SELECT session_id,
       'agroup_legacy_' || session_id,
       strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
FROM _legacy_sessions;

INSERT OR IGNORE INTO asset_group_members (group_id, asset_id, added_at)
SELECT 'agroup_legacy_' || session_id,
       asset_id,
       strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
FROM _legacy_session_assets;

-- ---------- 7. 清理临时表
DROP TABLE _asset_facts_backup;
DROP TABLE _legacy_sessions;
DROP TABLE _legacy_session_assets;
DROP TABLE _asset_merge;
