-- 0006_notify_llm_records：通知渠道 / 投递记录 + LLM 请求记录

CREATE TABLE notify_channels (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    url TEXT NOT NULL,
    secret TEXT,
    events TEXT NOT NULL DEFAULT '[]',
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE notify_deliveries (
    id TEXT PRIMARY KEY,
    channel_id TEXT,
    channel_name TEXT,
    event TEXT NOT NULL,
    ok INTEGER NOT NULL,
    status_code INTEGER,
    error TEXT,
    created_at TEXT NOT NULL
);

CREATE INDEX idx_notify_deliveries_created ON notify_deliveries(created_at);

CREATE TABLE llm_records (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT,
    run_id TEXT,
    subagent_id TEXT,
    role TEXT NOT NULL,
    profile TEXT,
    model TEXT,
    request_json TEXT NOT NULL,
    response_text TEXT,
    tool_calls_json TEXT,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    duration_ms INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL,
    error TEXT,
    created_at TEXT NOT NULL
);

CREATE INDEX idx_llm_records_session ON llm_records(session_id, id);
CREATE INDEX idx_llm_records_run ON llm_records(run_id, id);
CREATE INDEX idx_llm_records_role ON llm_records(role, id);
