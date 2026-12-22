-- 0008_memory_skips：记忆抽取器决定不记的内容（审计留痕）
CREATE TABLE memory_skips (
    id TEXT PRIMARY KEY,
    session_id TEXT,
    run_id TEXT,
    what TEXT NOT NULL,
    reason TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL
);

CREATE INDEX idx_memory_skips_session ON memory_skips(session_id, created_at);
