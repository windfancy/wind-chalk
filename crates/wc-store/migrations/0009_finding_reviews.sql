-- 0009_finding_reviews：把 finding 的审核状态从情报正文拆到独立实体
CREATE TABLE finding_reviews (
    finding_id TEXT PRIMARY KEY,
    verification_status TEXT NOT NULL DEFAULT 'unverified',
    poe_level TEXT NOT NULL DEFAULT 'poc',
    verification_note TEXT,
    evidence_ids TEXT NOT NULL DEFAULT '[]',
    verified_by TEXT,
    verified_at TEXT,
    retest_count INTEGER NOT NULL DEFAULT 0,
    retest_task_id TEXT,
    last_retested_at TEXT,
    updated_at TEXT NOT NULL
);

-- 搬迁当前值（每条 finding 一行）
INSERT INTO finding_reviews (
    finding_id, verification_status, poe_level, verification_note, evidence_ids,
    verified_by, verified_at, retest_count, retest_task_id, last_retested_at, updated_at
)
SELECT id, verification_status, poe_level, verification_note, evidence_ids,
       verified_by, verified_at, retest_count, retest_task_id, last_retested_at, created_at
FROM board_findings;

-- 删除 board_findings 上的旧审核列（用户确认：旧 POE 列删掉）
ALTER TABLE board_findings DROP COLUMN verification_status;
ALTER TABLE board_findings DROP COLUMN poe_level;
ALTER TABLE board_findings DROP COLUMN verification_note;
ALTER TABLE board_findings DROP COLUMN evidence_ids;
ALTER TABLE board_findings DROP COLUMN verified_by;
ALTER TABLE board_findings DROP COLUMN verified_at;
ALTER TABLE board_findings DROP COLUMN retest_count;
ALTER TABLE board_findings DROP COLUMN retest_task_id;
ALTER TABLE board_findings DROP COLUMN last_retested_at;
