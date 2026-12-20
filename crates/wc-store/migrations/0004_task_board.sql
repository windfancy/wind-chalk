-- 0004_task_board：任务白板（任务下发 / 状态 / 验收）与关键情报共享
CREATE TABLE board_tasks (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT,
    plan_node_key TEXT,
    title TEXT NOT NULL,
    description TEXT,
    acceptance TEXT,
    status TEXT NOT NULL DEFAULT 'pending',
    owner TEXT,
    priority INTEGER NOT NULL DEFAULT 0,
    result_summary TEXT,
    review_note TEXT,
    created_by TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    position INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_board_tasks_session ON board_tasks(session_id, position);
CREATE INDEX idx_board_tasks_plan_node ON board_tasks(session_id, plan_node_key);

CREATE TABLE board_findings (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT,
    task_id TEXT,
    kind TEXT NOT NULL DEFAULT 'insight',
    content TEXT NOT NULL,
    source TEXT,
    created_at TEXT NOT NULL
);

CREATE INDEX idx_board_findings_session ON board_findings(session_id, created_at);
