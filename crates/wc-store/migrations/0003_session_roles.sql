-- 0003_session_roles.sql — 会话级角色覆盖（§4.8：PUT /api/sessions/{id}/roles）
-- down: 开发期直接删除 data/wind-chalk.db（无历史数据；正式版不提供 down 迁移）

CREATE TABLE session_role_bindings(
    session_id TEXT NOT NULL,
    role TEXT NOT NULL,              -- executor / planner / compactor / memory / judge / digest / worker
    profile TEXT NOT NULL,           -- 覆盖为哪个 model_profiles.name
    updated_at TEXT NOT NULL,
    PRIMARY KEY(session_id, role)
);
