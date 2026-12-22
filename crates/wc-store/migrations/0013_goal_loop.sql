-- 0013_goal_loop：目标级评估与增量重规划（goal_status / loop_count / 修订历史）
ALTER TABLE plans ADD COLUMN goal_status TEXT;
ALTER TABLE plans ADD COLUMN loop_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE plans ADD COLUMN goal_criteria_json TEXT;

CREATE TABLE IF NOT EXISTS plan_revisions (
    id INTEGER PRIMARY KEY,
    plan_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    loop_count INTEGER NOT NULL DEFAULT 0,
    reason TEXT NOT NULL,
    gaps_json TEXT,
    changes_json TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_plan_revisions_plan ON plan_revisions(plan_id, revision);
