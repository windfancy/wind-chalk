-- 0015_workspace_archive_pricing_approval.sql
-- 会话归档与工作空间绑定、模型计价字段、提示资源启停、模型审批结构化审计。

CREATE TABLE workspaces(
    id INTEGER PRIMARY KEY,
    name TEXT UNIQUE NOT NULL,
    root_path TEXT UNIQUE NOT NULL,
    description TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

ALTER TABLE sessions ADD COLUMN archived_at TEXT;
ALTER TABLE sessions ADD COLUMN workspace_id INTEGER REFERENCES workspaces(id) ON DELETE SET NULL;
CREATE INDEX idx_sessions_archived ON sessions(archived_at, updated_at);

ALTER TABLE model_profiles ADD COLUMN pricing_json TEXT;
ALTER TABLE usage_ledger ADD COLUMN cache_creation_tokens INTEGER NOT NULL DEFAULT 0;
ALTER TABLE approval_decisions ADD COLUMN details_json TEXT;

-- 提示资源启停（内置技能编译进二进制，启停状态存这里；手动资源也统一由此控制）
CREATE TABLE resource_states(
    scope TEXT NOT NULL,      -- builtin / global / project
    kind TEXT NOT NULL,       -- skill / template
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    updated_at TEXT NOT NULL,
    PRIMARY KEY(scope, kind, name)
);
