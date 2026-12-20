-- 0007_finding_verification_approval_scope：finding 验证/POE、审批决策审计、会话目标范围

ALTER TABLE board_findings ADD COLUMN verification_status TEXT NOT NULL DEFAULT 'unverified';
ALTER TABLE board_findings ADD COLUMN poe_level TEXT NOT NULL DEFAULT 'poc';
ALTER TABLE board_findings ADD COLUMN verification_note TEXT;
ALTER TABLE board_findings ADD COLUMN evidence_ids TEXT NOT NULL DEFAULT '[]';
ALTER TABLE board_findings ADD COLUMN verified_by TEXT;
ALTER TABLE board_findings ADD COLUMN verified_at TEXT;
ALTER TABLE board_findings ADD COLUMN retest_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE board_findings ADD COLUMN retest_task_id TEXT;
ALTER TABLE board_findings ADD COLUMN last_retested_at TEXT;

CREATE TABLE finding_verifications (
    id TEXT PRIMARY KEY,
    finding_id TEXT NOT NULL,
    action TEXT NOT NULL,
    from_status TEXT,
    to_status TEXT NOT NULL,
    poe_level TEXT,
    note TEXT,
    evidence_ids TEXT NOT NULL DEFAULT '[]',
    actor TEXT,
    task_id TEXT,
    created_at TEXT NOT NULL
);

CREATE INDEX idx_finding_verifications_finding ON finding_verifications(finding_id, created_at);

-- 审批决定审计（runner / API 在每次审批决议时写入；decided_by: human / turbo / rule / system / timeout）
CREATE TABLE approval_decisions (
    id TEXT PRIMARY KEY,
    approval_id TEXT,
    session_id TEXT NOT NULL,
    run_id TEXT,
    tool_name TEXT NOT NULL,
    args_hash TEXT,
    risk TEXT,
    rule_hit TEXT,
    decision TEXT NOT NULL,
    decided_by TEXT NOT NULL,
    reason TEXT,
    created_at TEXT NOT NULL
);

CREATE INDEX idx_approval_decisions_session ON approval_decisions(session_id, created_at);

-- 会话级目标范围覆盖（JSON 数组；NULL = 继承全局 tools.target_scope）
ALTER TABLE sessions ADD COLUMN target_scope TEXT;
