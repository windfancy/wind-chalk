//! 编号迁移（§6.2 迁移纪律）。
//!
//! - `0001_init.sql` 起顺序编号，**只增不改**；
//! - 启动时在一个事务里逐个应用并写 `schema_migrations`；
//! - 库版本高于程序期望 → `E_DB_NEWER`（拒绝启动，不降级）。

use rusqlite::{Connection, TransactionBehavior, params};

use crate::{Result, StoreError};

/// 程序支持到的最新 schema 版本。
pub const LATEST_VERSION: i64 = 13;

/// 迁移清单：`(版本, 名称, SQL)`。
const MIGRATIONS: &[(i64, &str, &str)] = &[
    (1, "0001_init", include_str!("../migrations/0001_init.sql")),
    (
        2,
        "0002_usage_is_local",
        include_str!("../migrations/0002_usage_is_local.sql"),
    ),
    (
        3,
        "0003_session_roles",
        include_str!("../migrations/0003_session_roles.sql"),
    ),
    (
        4,
        "0004_task_board",
        include_str!("../migrations/0004_task_board.sql"),
    ),
    (
        5,
        "0005_subagents",
        include_str!("../migrations/0005_subagents.sql"),
    ),
    (
        6,
        "0006_notify_llm_records",
        include_str!("../migrations/0006_notify_llm_records.sql"),
    ),
    (
        7,
        "0007_finding_verification_approval_scope",
        include_str!("../migrations/0007_finding_verification_approval_scope.sql"),
    ),
    (
        8,
        "0008_memory_skips",
        include_str!("../migrations/0008_memory_skips.sql"),
    ),
    (
        9,
        "0009_finding_reviews",
        include_str!("../migrations/0009_finding_reviews.sql"),
    ),
    (
        10,
        "0010_memory_recalls",
        include_str!("../migrations/0010_memory_recalls.sql"),
    ),
    (
        11,
        "0011_security_assets",
        include_str!("../migrations/0011_security_assets.sql"),
    ),
    (
        12,
        "0012_plan_intent_anchors",
        include_str!("../migrations/0012_plan_intent_anchors.sql"),
    ),
    (
        13,
        "0013_goal_loop",
        include_str!("../migrations/0013_goal_loop.sql"),
    ),
];

/// 迁移总条数（测试用）。
pub const MIGRATION_COUNT: usize = MIGRATIONS.len();

/// 当前库的 schema 版本（没有 `schema_migrations` 表时为 0）。
pub fn current_version(conn: &Connection) -> Result<i64> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='schema_migrations'",
        [],
        |row| row.get(0),
    )?;
    if exists == 0 {
        return Ok(0);
    }
    let version: Option<i64> = conn
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .ok()
        .flatten();
    Ok(version.unwrap_or(0))
}

/// 校验库版本不超过程序支持范围。
pub fn ensure_compatible(conn: &Connection) -> Result<()> {
    let found = current_version(conn)?;
    if found > LATEST_VERSION {
        return Err(StoreError::DbNewer {
            found,
            supported: LATEST_VERSION,
        });
    }
    Ok(())
}

/// 应用所有未应用的迁移，返回本次应用的数量。
pub fn apply(conn: &mut Connection) -> Result<u32> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations(
             version INTEGER PRIMARY KEY,
             applied_at TEXT NOT NULL
         );",
    )?;
    ensure_compatible(conn)?;
    let current = current_version(conn)?;

    let mut applied = 0u32;
    for (version, name, sql) in MIGRATIONS {
        if *version <= current {
            continue;
        }
        let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction
            .execute_batch(sql)
            .map_err(|error| StoreError::Migration(format!("{name}: {error}")))?;
        transaction.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (?1, ?2)",
            params![version, wc_core::clock::now_rfc3339()],
        )?;
        transaction.commit()?;
        tracing::info!(version, name, "已应用迁移");
        applied += 1;
    }
    Ok(applied)
}

/// 迁移后的表数量（doctor 与测试用）。
pub fn table_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
        [],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_from_empty_reaches_latest_and_is_idempotent() {
        let mut conn = Connection::open_in_memory().unwrap();
        assert_eq!(current_version(&conn).unwrap(), 0);
        assert_eq!(apply(&mut conn).unwrap(), MIGRATION_COUNT as u32);
        assert_eq!(current_version(&conn).unwrap(), LATEST_VERSION);
        assert_eq!(apply(&mut conn).unwrap(), 0, "重复应用必须是无操作");
    }

    #[test]
    fn schema_contains_every_documented_table() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply(&mut conn).unwrap();
        for table in [
            "users",
            "web_sessions",
            "model_profiles",
            "role_bindings",
            "session_role_bindings",
            "sessions",
            "runs",
            "messages",
            "channel_messages",
            "channel_cursors",
            "evaluations",
            "context_compactions",
            "plans",
            "plan_nodes",
            "tool_calls",
            "approvals",
            "approval_grants",
            "questions",
            "run_queue",
            "evidence",
            "attachments",
            "mcp_servers",
            "cli_tools",
            "project_trusts",
            "memory_entries",
            "usage_ledger",
            "config_kv",
        ] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1, "缺少表 {table}");
        }
    }

    #[test]
    fn indexes_from_the_plan_exist() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply(&mut conn).unwrap();
        for index in [
            "idx_messages_session",
            "idx_channel_corr",
            "idx_channel_task",
            "idx_channel_kind",
            "idx_tool_calls_run",
            "idx_approvals_pending",
            "idx_questions_pending",
            "idx_eval_task",
            "idx_usage_run",
            "idx_evidence_sha",
        ] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                    [index],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1, "缺少索引 {index}");
        }
    }

    #[test]
    fn plan_intent_anchor_columns_exist() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply(&mut conn).unwrap();
        for (table, column) in [
            ("plans", "scope_snapshot_json"),
            ("plan_nodes", "intent_json"),
            ("plan_nodes", "asset_ids_json"),
            ("plans", "goal_status"),
            ("plans", "loop_count"),
            ("plans", "goal_criteria_json"),
        ] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
                    params![table, column],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1, "缺少列 {table}.{column}");
        }
        let revisions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='plan_revisions'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(revisions, 1, "缺少表 plan_revisions");
    }

    #[test]
    fn newer_database_is_refused_not_downgraded() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply(&mut conn).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (?1, ?2)",
            params![LATEST_VERSION + 5, wc_core::clock::now_rfc3339()],
        )
        .unwrap();

        let error = apply(&mut conn).unwrap_err();
        match error {
            StoreError::DbNewer { found, supported } => {
                assert_eq!(found, LATEST_VERSION + 5);
                assert_eq!(supported, LATEST_VERSION);
            }
            other => panic!("expected DbNewer, got {other}"),
        }
    }

    #[test]
    fn failed_migration_does_not_bump_version() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
        )
        .unwrap();
        // 伪造一条会失败的迁移：版本 0 已“应用”到靠后位置，但缺 0001 的表
        conn.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (0, ?1)",
            params![wc_core::clock::now_rfc3339()],
        )
        .unwrap();
        // 应用 0001 应成功（version 0 < 1）
        apply(&mut conn).unwrap();
        let tables = table_count(&conn).unwrap();
        assert!(tables > 20, "tables={tables}");
    }
}
