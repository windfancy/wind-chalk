-- 0014_exploration_graph：事实/血缘/锚点（探索图）+ 修订触发原因
CREATE TABLE IF NOT EXISTS exploration_facts (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT,
    node_key TEXT,
    kind TEXT NOT NULL,
    fact_type TEXT NOT NULL DEFAULT 'result',
    content TEXT NOT NULL,
    asset_ids_json TEXT,
    evidence_ids_json TEXT,
    source TEXT NOT NULL DEFAULT 'executor',
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_exploration_facts_session ON exploration_facts(session_id, created_at);

CREATE TABLE IF NOT EXISTS exploration_edges (
    id INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL,
    src_type TEXT NOT NULL,
    src_id TEXT NOT NULL,
    rel TEXT NOT NULL,
    dst_type TEXT NOT NULL,
    dst_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(session_id, src_type, src_id, rel, dst_type, dst_id)
);
CREATE INDEX IF NOT EXISTS idx_exploration_edges_session ON exploration_edges(session_id);

CREATE TABLE IF NOT EXISTS exploration_anchors (
    id INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL,
    node_type TEXT NOT NULL,
    node_id TEXT NOT NULL,
    asset_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(session_id, node_type, node_id, asset_id)
);
CREATE INDEX IF NOT EXISTS idx_exploration_anchors_session ON exploration_anchors(session_id);
CREATE INDEX IF NOT EXISTS idx_exploration_anchors_asset ON exploration_anchors(asset_id);

ALTER TABLE plan_revisions ADD COLUMN trigger TEXT;
