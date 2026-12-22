-- 0011_security_assets：专业安全测试的数据底座（资产 / 资产事实 / 流量记录索引）
CREATE TABLE IF NOT EXISTS assets (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    value TEXT NOT NULL,
    label TEXT NOT NULL DEFAULT '',
    attributes_json TEXT,
    source_tool TEXT,
    evidence_id TEXT,
    first_seen_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL,
    UNIQUE(session_id, kind, value)
);
CREATE INDEX IF NOT EXISTS idx_assets_session_kind ON assets(session_id, kind);

CREATE TABLE IF NOT EXISTS asset_facts (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    asset_id TEXT NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
    fact_type TEXT NOT NULL,
    value TEXT NOT NULL,
    evidence_id TEXT,
    source_tool TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_asset_facts_asset ON asset_facts(asset_id);

CREATE TABLE IF NOT EXISTS traffic_records (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT,
    tool_call_id TEXT,
    direction TEXT NOT NULL,
    endpoint TEXT NOT NULL,
    status_code INTEGER,
    evidence_id TEXT NOT NULL,
    meta_json TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_traffic_session ON traffic_records(session_id, created_at);
