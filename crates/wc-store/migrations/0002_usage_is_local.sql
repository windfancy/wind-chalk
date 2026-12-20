-- 0002_usage_is_local.sql — 用量台账记下「本地还是云端」，供本地占比统计（§4.7.4）
-- down: ALTER TABLE usage_ledger DROP COLUMN is_local（SQLite 3.35+ 支持）
ALTER TABLE usage_ledger ADD COLUMN is_local INTEGER NOT NULL DEFAULT 0;
