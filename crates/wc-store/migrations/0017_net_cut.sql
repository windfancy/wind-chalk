-- 0017_net_cut：净切（不保留兼容性）
-- 1) 物理删除评估闭环相关的表/列/行：evaluations、plan_revisions、plans 的目标评估字段、
--    plan_nodes 的 kind/acceptance/verdict、planning/judge 废弃配置键、judge 角色绑定与调用流水、
--    eval 通道历史消息、evaluation 压缩记录、0001 死表 approvals；
-- 2) 证据关联模型净切：evidence 主表去 ref_count/run_id/tool_call_id/meta_json，关联走 evidence_links；
--    finding_reviews.evidence_ids JSON 列改真外键表 finding_evidence；
-- 3) tool_calls 重建为内部 ULID 主键 + call_id 普通列；
-- 4) board_tasks.plan_node_key 唯一化；board_findings 增加 fix_status；asset_facts 去重唯一索引；
--    model_profiles 名称大小写不敏感唯一化。

-- ========== 1. 评估闭环相关数据清除 ==========
DROP TABLE IF EXISTS evaluations;
DROP TABLE IF EXISTS plan_revisions;
DROP TABLE IF EXISTS approvals;

DELETE FROM config_kv WHERE key IN (
    'planning.goal_eval_enabled',
    'planning.node_wake_replan',
    'planning.max_loops',
    'judge.send_evidence_body'
);

DELETE FROM role_bindings WHERE role = 'judge';
DELETE FROM session_role_bindings WHERE role = 'judge';
DELETE FROM llm_records WHERE role = 'judge';

DELETE FROM channel_messages WHERE channel = 'eval' OR kind IN ('evaluation.result', 'goal.outcome', 'feedback');
DELETE FROM context_compactions WHERE manager = 'evaluation';

UPDATE plan_nodes SET status = 'skipped' WHERE status = 'superseded';

ALTER TABLE plans DROP COLUMN goal_status;
ALTER TABLE plans DROP COLUMN goal_criteria_json;
ALTER TABLE plans DROP COLUMN loop_count;
ALTER TABLE plans DROP COLUMN scope_snapshot_json;

ALTER TABLE plan_nodes DROP COLUMN kind;
ALTER TABLE plan_nodes DROP COLUMN acceptance_json;
ALTER TABLE plan_nodes DROP COLUMN verdict_json;

-- ========== 2. 证据关联模型净切 ==========
-- 先备份旧 evidence 的关联列（run_id/tool_call_id/meta_json），再重建主表，
-- 最后建 evidence_links 并从备份回填（FK 开启时不能先建子表再 DROP 父表）。
CREATE TEMP TABLE _evidence_old AS
SELECT id, session_id, run_id, tool_call_id, node_key, meta_json, created_at FROM (
    SELECT id, session_id, run_id, tool_call_id, NULL AS node_key, meta_json, created_at FROM evidence
);
CREATE TEMP TABLE _evidence_keep AS
SELECT id AS old_id,
       first_value(id) OVER (PARTITION BY session_id, sha256, kind ORDER BY created_at, id) AS keep_id
FROM evidence;

CREATE TABLE evidence_new (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    path TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    mime TEXT,
    created_at TEXT NOT NULL
);
INSERT INTO evidence_new (id, session_id, kind, sha256, path, bytes, mime, created_at)
SELECT e.id, e.session_id, e.kind, e.sha256, e.path, e.bytes, e.mime, e.created_at
FROM evidence e
JOIN _evidence_keep k ON k.old_id = e.id AND k.old_id = k.keep_id;
DROP TABLE evidence;
ALTER TABLE evidence_new RENAME TO evidence;
CREATE UNIQUE INDEX idx_evidence_dedup ON evidence(session_id, sha256, kind);
CREATE INDEX idx_evidence_sha ON evidence(sha256);

CREATE TABLE evidence_links (
    id TEXT PRIMARY KEY,
    evidence_id TEXT NOT NULL REFERENCES evidence(id) ON DELETE CASCADE,
    session_id TEXT NOT NULL,
    run_id TEXT,
    tool_call_id TEXT,
    node_key TEXT,
    meta_json TEXT,
    created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX idx_evidence_links_unique ON evidence_links(
    evidence_id, COALESCE(run_id, ''), COALESCE(tool_call_id, ''), COALESCE(node_key, '')
);
CREATE INDEX idx_evidence_links_session_run ON evidence_links(session_id, run_id);
CREATE INDEX idx_evidence_links_tool ON evidence_links(tool_call_id);

INSERT OR IGNORE INTO evidence_links (id, evidence_id, session_id, run_id, tool_call_id, node_key, meta_json, created_at)
SELECT 'el_' || substr(lower(hex(randomblob(13))), 1, 26),
       COALESCE(k.keep_id, o.id), o.session_id, o.run_id, o.tool_call_id, o.node_key, o.meta_json, o.created_at
FROM _evidence_old o
LEFT JOIN _evidence_keep k ON k.old_id = o.id
WHERE COALESCE(k.keep_id, o.id) IN (SELECT id FROM evidence);
DROP TABLE _evidence_keep;
DROP TABLE _evidence_old;

-- finding_reviews.evidence_ids JSON 列 → 真外键 finding_evidence（孤儿/非法 id 丢弃）
CREATE TABLE finding_evidence (
    finding_id TEXT NOT NULL REFERENCES board_findings(id) ON DELETE CASCADE,
    evidence_id TEXT NOT NULL REFERENCES evidence(id) ON DELETE CASCADE,
    source TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL,
    PRIMARY KEY (finding_id, evidence_id)
);
CREATE INDEX idx_finding_evidence_evidence ON finding_evidence(evidence_id);

INSERT OR IGNORE INTO finding_evidence (finding_id, evidence_id, source, created_at)
SELECT fr.finding_id,
       j.value,
       'migrated',
       fr.updated_at
FROM finding_reviews fr, json_each(fr.evidence_ids) j
WHERE fr.evidence_ids IS NOT NULL
  AND json_valid(fr.evidence_ids)
  AND json_type(fr.evidence_ids) = 'array'
  AND j.type = 'text'
  AND EXISTS (SELECT 1 FROM board_findings bf WHERE bf.id = fr.finding_id)
  AND EXISTS (SELECT 1 FROM evidence e WHERE e.id = j.value);

ALTER TABLE finding_reviews DROP COLUMN evidence_ids;

-- ========== 3. tool_calls 重建 ==========
CREATE TABLE tool_calls_new (
    id TEXT PRIMARY KEY,
    call_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    run_id TEXT,
    message_id INTEGER,
    tool_name TEXT NOT NULL,
    args_json TEXT NOT NULL,
    risk TEXT NOT NULL,
    status TEXT NOT NULL,
    approval_id TEXT,
    evidence_id TEXT,
    started_at TEXT,
    ended_at TEXT,
    duration_ms INTEGER
);
DROP TABLE tool_calls;
ALTER TABLE tool_calls_new RENAME TO tool_calls;
CREATE INDEX idx_tool_calls_session_run ON tool_calls(session_id, run_id);
CREATE INDEX idx_tool_calls_call_id ON tool_calls(call_id);
CREATE INDEX idx_tool_calls_status ON tool_calls(status);

-- ========== 4. 其他结构收敛 ==========
ALTER TABLE board_findings ADD COLUMN fix_status TEXT;

-- 白板任务按 (session_id, plan_node_key) 唯一（先清重复行保留最新一条）
DELETE FROM board_tasks
WHERE plan_node_key IS NOT NULL
  AND rowid NOT IN (
      SELECT MAX(rowid) FROM board_tasks WHERE plan_node_key IS NOT NULL GROUP BY session_id, plan_node_key
  );
DROP INDEX IF EXISTS idx_board_tasks_plan_node;
CREATE UNIQUE INDEX idx_board_tasks_plan_node ON board_tasks(session_id, plan_node_key)
    WHERE plan_node_key IS NOT NULL;

-- asset_facts 去重（保留最早一条）并建唯一索引
DELETE FROM asset_facts
WHERE rowid NOT IN (
    SELECT MIN(rowid) FROM asset_facts GROUP BY asset_id, fact_type, value
);
CREATE UNIQUE INDEX idx_asset_facts_unique ON asset_facts(asset_id, fact_type, value);

-- model_profiles 名称大小写不敏感唯一化：同组保留 updated_at 最新（并列取 id 最大）
CREATE TEMP TABLE _profile_keep AS
SELECT id AS old_id,
       first_value(id) OVER (PARTITION BY lower(name) ORDER BY updated_at DESC, id DESC) AS keep_id
FROM model_profiles;

UPDATE role_bindings
SET profile_id = (SELECT keep_id FROM _profile_keep WHERE old_id = role_bindings.profile_id)
WHERE profile_id IN (SELECT old_id FROM _profile_keep WHERE old_id != keep_id);

DELETE FROM model_profiles
WHERE id IN (SELECT old_id FROM _profile_keep WHERE old_id != keep_id);
DROP TABLE _profile_keep;

CREATE UNIQUE INDEX idx_model_profiles_name_nocase ON model_profiles(name COLLATE NOCASE);

-- memory 摘要唯一化（先清理旧重复行保留最新一条）
DELETE FROM memory_entries
WHERE scope = 'session' AND session_id IS NOT NULL
  AND rowid NOT IN (
      SELECT MAX(rowid) FROM memory_entries WHERE scope = 'session' AND session_id IS NOT NULL GROUP BY session_id
  );
CREATE UNIQUE INDEX idx_memory_session_unique ON memory_entries(session_id) WHERE scope = 'session';
DELETE FROM memory_entries
WHERE scope = 'daily' AND day IS NOT NULL
  AND rowid NOT IN (
      SELECT MAX(rowid) FROM memory_entries WHERE scope = 'daily' AND day IS NOT NULL GROUP BY day
  );
CREATE UNIQUE INDEX idx_memory_daily_unique ON memory_entries(day) WHERE scope = 'daily';
