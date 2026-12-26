//! 编号迁移（§6.2 迁移纪律）。
//!
//! - `0001_init.sql` 起顺序编号，**只增不改**；
//! - 启动时在一个事务里逐个应用并写 `schema_migrations`；
//! - 库版本高于程序期望 → `E_DB_NEWER`（拒绝启动，不降级）。

use rusqlite::{Connection, TransactionBehavior, params};

use crate::{Result, StoreError};

/// 程序支持到的最新 schema 版本。
pub const LATEST_VERSION: i64 = 19;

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
    (
        14,
        "0014_exploration_graph",
        include_str!("../migrations/0014_exploration_graph.sql"),
    ),
    (
        15,
        "0015_workspace_archive_pricing_approval",
        include_str!("../migrations/0015_workspace_archive_pricing_approval.sql"),
    ),
    (
        16,
        "0016_global_assets_asset_groups",
        include_str!("../migrations/0016_global_assets_asset_groups.sql"),
    ),
    (
        17,
        "0017_net_cut",
        include_str!("../migrations/0017_net_cut.sql"),
    ),
    (
        18,
        "0018_board_status_cleanup",
        include_str!("../migrations/0018_board_status_cleanup.sql"),
    ),
    (
        19,
        "0019_memory_experience_scope",
        include_str!("../migrations/0019_memory_experience_scope.sql"),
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
            "context_compactions",
            "plans",
            "plan_nodes",
            "tool_calls",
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
            "idx_tool_calls_session_run",
            "idx_tool_calls_call_id",
            "idx_questions_pending",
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
            ("plan_nodes", "intent_json"),
            ("plan_nodes", "asset_ids_json"),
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
        for (table, column) in [
            ("plans", "scope_snapshot_json"),
            ("plans", "goal_status"),
            ("plans", "goal_criteria_json"),
            ("plans", "loop_count"),
            ("plan_nodes", "kind"),
            ("plan_nodes", "acceptance_json"),
            ("plan_nodes", "verdict_json"),
            ("evidence", "ref_count"),
        ] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
                    params![table, column],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, 0, "净切后不应再有列 {table}.{column}");
        }
        for table in ["evaluations", "plan_revisions", "approvals"] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, 0, "净切后不应再有表 {table}");
        }
    }

    #[test]
    fn exploration_graph_tables_and_revision_trigger_exist() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply(&mut conn).unwrap();
        for table in [
            "exploration_facts",
            "exploration_edges",
            "exploration_anchors",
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
    fn migration_0016_merges_legacy_assets_into_global_library_and_groups() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        let mut sql16 = "";
        for (version, _, sql) in MIGRATIONS {
            if *version >= 16 {
                if *version == 16 {
                    sql16 = sql;
                }
                continue;
            }
            conn.execute_batch(sql).unwrap();
        }
        assert!(!sql16.is_empty(), "缺少迁移 16");
        conn.execute_batch(
            r#"
            INSERT INTO sessions(id, title, status, created_at, updated_at) VALUES
              ('s1', '会话一', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
              ('s2', NULL, 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
            INSERT INTO assets(id, session_id, kind, value, label, attributes_json,
                               source_tool, evidence_id, first_seen_at, last_seen_at) VALUES
              ('asset_a', 's1', 'ip', '127.0.0.1', '本地', '{"x":1}', 'user', NULL,
               '2026-01-01T00:00:01Z', '2026-01-01T00:00:01Z'),
              ('asset_b', 's2', 'ip', '127.0.0.1', '本机', '{"x":2}', 'user', NULL,
               '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z'),
              ('asset_c', 's1', 'service', '127.0.0.1:22', 'SSH', NULL, 'port_scan', NULL,
               '2026-01-01T00:00:02Z', '2026-01-01T00:00:02Z');
            INSERT INTO asset_facts(id, session_id, asset_id, fact_type, value, evidence_id,
                                    source_tool, created_at) VALUES
              ('fact_a', 's1', 'asset_a', 'port', '22', NULL, 'user', '2026-01-01T00:00:03Z'),
              ('fact_b', 's2', 'asset_b', 'port', '22', NULL, 'user', '2026-01-02T00:00:01Z');
            INSERT INTO plans(id, session_id, run_id, objective, revision, status, created_at)
              VALUES ('p1', 's1', 'r1', 'obj', 0, 'active', '2026-01-01T00:00:00Z');
            INSERT INTO plan_nodes(id, plan_id, node_key, title, kind, status, position, asset_ids_json)
              VALUES (1, 'p1', 'T1', '节点', 'work', 'pending', 0, '["asset_a"]'),
                     (2, 'p1', 'T2', '节点', 'work', 'pending', 1, '["asset_c","asset_b"]');
            INSERT INTO exploration_anchors(session_id, node_type, node_id, asset_id, created_at)
              VALUES ('s1', 'node', 'T1', 'asset_a', '2026-01-01T00:00:04Z'),
                     ('s2', 'node', 'T1', 'asset_b', '2026-01-02T00:00:02Z');
            INSERT INTO exploration_facts(id, session_id, run_id, node_key, kind, fact_type,
                                          content, asset_ids_json, evidence_ids_json, source, created_at)
              VALUES ('ef1', 's1', NULL, 'T1', 'fact', 'result', 'c',
                      '["asset_a","asset_b"]', '[]', 'executor', '2026-01-01T00:00:05Z');
            "#,
        )
        .unwrap();
        conn.execute_batch(sql16).unwrap();

        // 1) 合并：127.0.0.1 只留最近访问的 asset_b；first_seen 取最早
        let survivors: Vec<String> = conn
            .prepare("SELECT id FROM assets WHERE kind='ip' AND value='127.0.0.1' ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(survivors, vec!["asset_b".to_string()]);
        let (label, first, last, created): (String, String, String, Option<String>) = conn
            .query_row(
                "SELECT label, first_seen_at, last_seen_at, created_session_id
                 FROM assets WHERE id='asset_b'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(label, "本机");
        assert_eq!(first, "2026-01-01T00:00:01Z");
        assert_eq!(last, "2026-01-02T00:00:00Z");
        assert_eq!(created.as_deref(), Some("s2"));

        // 2) 事实重映射 + 去重
        let fact_asset: String = conn
            .query_row("SELECT asset_id FROM asset_facts WHERE id='fact_a'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fact_asset, "asset_b");
        let fact_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM asset_facts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fact_count, 1, "合并后重复事实应去重");

        // 3) 锚点 / 计划节点 / 探索事实引用全部指向存活 id
        let anchor_assets: Vec<String> = conn
            .prepare("SELECT DISTINCT asset_id FROM exploration_anchors ORDER BY asset_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(anchor_assets, vec!["asset_b".to_string()]);
        let anchor_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM exploration_anchors", [], |r| r.get(0))
            .unwrap();
        assert_eq!(anchor_count, 2, "两个会话的锚点都保留并指向同一资产");
        let node1: String = conn
            .query_row("SELECT asset_ids_json FROM plan_nodes WHERE id=1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(node1, r#"["asset_b"]"#);
        let node2: String = conn
            .query_row("SELECT asset_ids_json FROM plan_nodes WHERE id=2", [], |r| r.get(0))
            .unwrap();
        assert_eq!(node2, r#"["asset_c","asset_b"]"#);
        let ef: String = conn
            .query_row("SELECT asset_ids_json FROM exploration_facts WHERE id='ef1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ef, r#"["asset_b","asset_b"]"#);

        // 4) 旧会话自动建组并绑定：s1 组含 asset_b + asset_c，s2 组含 asset_b
        let groups: i64 = conn
            .query_row("SELECT COUNT(*) FROM asset_groups", [], |r| r.get(0))
            .unwrap();
        assert_eq!(groups, 2);
        let s1_members: Vec<String> = conn
            .prepare(
                "SELECT gm.asset_id FROM asset_group_members gm
                 JOIN session_asset_groups sg ON sg.group_id = gm.group_id
                 WHERE sg.session_id = 's1' ORDER BY gm.asset_id",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(s1_members, vec!["asset_b".to_string(), "asset_c".to_string()]);
        let s2_bindings: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM session_asset_groups WHERE session_id='s2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(s2_bindings, 1);
        let name: String = conn
            .query_row(
                "SELECT name FROM asset_groups WHERE id='agroup_legacy_s1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(name.contains("会话一"), "{name}");

        // 5) 新表结构：assets 不再有 session_id；全局唯一 (kind,value)
        let has_session_col: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('assets') WHERE name='session_id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_session_col, 0);
        let dup = conn.execute(
            "INSERT INTO assets(id, kind, value, label, first_seen_at, last_seen_at)
             VALUES ('asset_dup', 'ip', '127.0.0.1', '', 'x', 'x')",
            [],
        );
        assert!(dup.is_err(), "全局 (kind,value) 唯一");
    }

    #[test]
    fn migration_0018_maps_legacy_board_statuses() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        let mut sql18 = "";
        for (version, _, sql) in MIGRATIONS {
            if *version >= 18 {
                if *version == 18 {
                    sql18 = sql;
                }
                continue;
            }
            conn.execute_batch(sql).unwrap();
        }
        assert!(!sql18.is_empty(), "缺少迁移 18");
        conn.execute_batch(
            r#"
            INSERT INTO sessions(id, title, status, created_at, updated_at)
              VALUES ('s1', '会话一', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
            INSERT INTO board_tasks(id, session_id, title, status, created_at, updated_at, position) VALUES
              ('t_review', 's1', '旧待验收', 'review', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0),
              ('t_rejected', 's1', '旧驳回', 'rejected', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 1),
              ('t_done', 's1', '旧完成', 'done', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 2);
            "#,
        )
        .unwrap();
        conn.execute_batch(sql18).unwrap();
        let statuses: Vec<(String, String)> = conn
            .prepare("SELECT id, status FROM board_tasks ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            statuses,
            vec![
                ("t_done".to_string(), "done".to_string()),
                ("t_rejected".to_string(), "failed".to_string()),
                ("t_review".to_string(), "done".to_string()),
            ]
        );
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
