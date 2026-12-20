-- 0005_subagents：子代理模式（子会话承载 + subagents 元数据）
ALTER TABLE sessions ADD COLUMN parent_session_id TEXT;
ALTER TABLE sessions ADD COLUMN kind TEXT NOT NULL DEFAULT 'chat';
ALTER TABLE sessions ADD COLUMN subagent_role TEXT;

CREATE TABLE subagents (
    id TEXT PRIMARY KEY,
    root_session_id TEXT NOT NULL,
    child_session_id TEXT NOT NULL UNIQUE,
    parent_run_id TEXT,
    task_id TEXT,
    name TEXT NOT NULL,
    role TEXT NOT NULL DEFAULT 'executor',
    profile TEXT,
    instruction TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'queued',
    depth INTEGER NOT NULL DEFAULT 1,
    max_turns INTEGER,
    max_tokens INTEGER,
    result_summary TEXT,
    error TEXT,
    created_at TEXT NOT NULL,
    started_at TEXT,
    ended_at TEXT,
    updated_at TEXT NOT NULL
);

CREATE INDEX idx_subagents_root ON subagents(root_session_id, created_at);
CREATE INDEX idx_subagents_child ON subagents(child_session_id);
CREATE INDEX idx_subagents_task ON subagents(task_id);
CREATE INDEX idx_sessions_parent ON sessions(parent_session_id);
