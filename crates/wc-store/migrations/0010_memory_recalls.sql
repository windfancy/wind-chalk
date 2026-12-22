-- 记忆召回注入记录（0.2.0）：每次召回记一行，供记忆页/诊断审计（保留 2000 行 / 30 天，gc 清理）
CREATE TABLE IF NOT EXISTS memory_recalls (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  run_id TEXT,
  query TEXT NOT NULL DEFAULT '',
  injected_ids_json TEXT NOT NULL DEFAULT '[]',
  candidates_count INTEGER NOT NULL DEFAULT 0,
  injected_count INTEGER NOT NULL DEFAULT 0,
  block_tokens INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_memory_recalls_session ON memory_recalls(session_id, created_at);
CREATE INDEX IF NOT EXISTS idx_memory_recalls_created ON memory_recalls(created_at);
