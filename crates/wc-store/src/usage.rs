//! 用量台账（`usage_ledger`，§4.6）：按角色 / 模型 / 本地或云端汇总。

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::Result;
use crate::store_channel::SqliteStore;

/// 一条用量记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageRecord {
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub role: String,
    pub profile_id: Option<i64>,
    pub model: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    #[serde(default)]
    pub cache_creation_tokens: i64,
    pub cost_usd: Option<f64>,
    pub price_version: Option<String>,
    /// `ok` / `fallback` / `error`。
    pub status: String,
    pub is_local: bool,
}

impl UsageRecord {
    pub fn total_tokens(&self) -> i64 {
        self.input_tokens + self.output_tokens + self.cache_read_tokens + self.cache_creation_tokens
    }
}

/// 汇总行（`GET /api/usage?group_by=role` 的单元）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageSummaryRow {
    pub role: String,
    pub is_local: bool,
    pub calls: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cost_usd: f64,
}

impl UsageSummaryRow {
    /// 该行的 token 总量。
    pub fn total_tokens(&self) -> i64 {
        self.input_tokens + self.output_tokens + self.cache_read_tokens + self.cache_creation_tokens
    }
}

impl SqliteStore {
    /// 记一条用量。
    pub async fn record_usage(&self, record: UsageRecord) -> Result<()> {
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO usage_ledger(session_id, run_id, role, profile_id, model, input_tokens,
                                              output_tokens, cache_read_tokens, cache_creation_tokens,
                                              cost_usd, price_version, status, is_local, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    params![
                        record.session_id,
                        record.run_id,
                        record.role,
                        record.profile_id,
                        record.model,
                        record.input_tokens,
                        record.output_tokens,
                        record.cache_read_tokens,
                        record.cache_creation_tokens,
                        record.cost_usd,
                        record.price_version,
                        record.status,
                        i64::from(record.is_local),
                        now,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// 按角色 + 本地/云端汇总（可按 session / run 过滤）。
    pub async fn usage_summary(
        &self,
        session_id: Option<&str>,
        run_id: Option<&str>,
    ) -> Result<Vec<UsageSummaryRow>> {
        let session_id = session_id.map(str::to_string);
        let run_id = run_id.map(str::to_string);
        self.db()
            .run(move |conn| {
                let mut sql = String::from(
                    "SELECT role, is_local, COUNT(*), COALESCE(SUM(input_tokens),0),
                            COALESCE(SUM(output_tokens),0), COALESCE(SUM(cache_read_tokens),0),
                            COALESCE(SUM(cache_creation_tokens),0), COALESCE(SUM(cost_usd),0.0)
                     FROM usage_ledger WHERE 1=1",
                );
                let mut values: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(session_id) = session_id {
                    values.push(rusqlite::types::Value::Text(session_id));
                    let n = values.len();
                    sql.push_str(&format!(
                        " AND (session_id = ?{n} OR session_id IN (SELECT id FROM sessions WHERE parent_session_id = ?{n}))"
                    ));
                }
                if let Some(run_id) = run_id {
                    values.push(rusqlite::types::Value::Text(run_id));
                    sql.push_str(&format!(" AND run_id = ?{}", values.len()));
                }
                sql.push_str(" GROUP BY role, is_local ORDER BY role ASC, is_local DESC");

                let mut statement = conn.prepare(&sql)?;
                let rows = statement.query_map(rusqlite::params_from_iter(values), |row| {
                    Ok(UsageSummaryRow {
                        role: row.get(0)?,
                        is_local: row.get::<_, i64>(1)? != 0,
                        calls: row.get(2)?,
                        input_tokens: row.get(3)?,
                        output_tokens: row.get(4)?,
                        cache_read_tokens: row.get(5)?,
                        cache_creation_tokens: row.get(6)?,
                        cost_usd: row.get(7)?,
                    })
                })?;
                let mut summary = Vec::new();
                for row in rows {
                    summary.push(row?);
                }
                Ok(summary)
            })
            .await
    }

    /// 某会话（含子代理子会话）累计已消耗的 token（重启后算剩余预算用）。
    pub async fn session_spent_tokens(&self, session_id: &str) -> Result<i64> {
        let session_id = session_id.to_string();
        self.db()
            .run(move |conn| {
                let total: i64 = conn.query_row(
                    "WITH RECURSIVE tree(id) AS (
                         SELECT id FROM sessions WHERE id = ?1
                         UNION ALL
                         SELECT s.id FROM sessions s JOIN tree t ON s.parent_session_id = t.id
                     )
                     SELECT COALESCE(SUM(input_tokens + output_tokens + COALESCE(cache_read_tokens,0) + COALESCE(cache_creation_tokens,0)), 0)
                     FROM usage_ledger WHERE session_id IN (SELECT id FROM tree) OR session_id = ?1",
                    params![session_id],
                    |row| row.get(0),
                )?;
                Ok(total)
            })
            .await
    }

    /// 某次运行已消耗的 token（预算恢复用，§3.4 / M4）。
    pub async fn run_spent_tokens(&self, run_id: &str) -> Result<i64> {
        let run_id = run_id.to_string();
        self.db()
            .run(move |conn| {
                let total: i64 = conn.query_row(
                    "SELECT COALESCE(SUM(input_tokens + output_tokens + COALESCE(cache_read_tokens,0) + COALESCE(cache_creation_tokens,0)), 0)
                     FROM usage_ledger WHERE run_id = ?1",
                    params![run_id],
                    |row| row.get(0),
                )?;
                Ok(total)
            })
            .await
    }
}

/// 把用量汇总拆成「本地 / 云端」占比（百分比，保留 1 位小数）。
pub fn local_share_percent(summary: &[UsageSummaryRow]) -> (f64, f64) {
    let mut local = 0i64;
    let mut cloud = 0i64;
    for row in summary {
        if row.is_local {
            local += row.total_tokens();
        } else {
            cloud += row.total_tokens();
        }
    }
    let total = local + cloud;
    if total == 0 {
        return (0.0, 0.0);
    }
    let local_percent = (local as f64 * 1000.0 / total as f64).round() / 10.0;
    (
        local_percent,
        (1000.0 - local_percent * 10.0).round() / 10.0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::migrations;

    fn store() -> SqliteStore {
        let db = Db::open_in_memory().unwrap();
        db.run_sync(|conn| {
            migrations::apply(conn)?;
            Ok(())
        })
        .unwrap();
        SqliteStore::new(db)
    }

    fn record(role: &str, is_local: bool, input: i64, output: i64) -> UsageRecord {
        UsageRecord {
            session_id: Some("s_1".into()),
            run_id: Some("r_1".into()),
            role: role.into(),
            profile_id: None,
            model: Some("m".into()),
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            cost_usd: if is_local { Some(0.0) } else { Some(0.5) },
            price_version: None,
            status: "ok".into(),
            is_local,
        }
    }

    #[tokio::test]
    async fn records_and_summarises_by_role_and_locality() {
        let store = store();
        store
            .record_usage(record("executor", true, 750, 50))
            .await
            .unwrap();
        store
            .record_usage(record("compactor", true, 60, 5))
            .await
            .unwrap();
        store
            .record_usage(record("planner", false, 24, 2))
            .await
            .unwrap();

        let summary = store.usage_summary(None, None).await.unwrap();
        assert_eq!(summary.len(), 3);
        let executor = summary.iter().find(|row| row.role == "executor").unwrap();
        assert!(executor.is_local);
        assert_eq!(executor.calls, 1);
        assert_eq!(executor.input_tokens, 750);
        assert_eq!(executor.total_tokens(), 800);

        let (local_percent, cloud_percent) = local_share_percent(&summary);
        assert!(
            local_percent > 96.0,
            "本地占比应 > 96%，实际 {local_percent}"
        );
        assert!((local_percent + cloud_percent - 100.0).abs() < 0.11);

        // 过滤
        let filtered = store.usage_summary(Some("s_other"), None).await.unwrap();
        assert!(filtered.is_empty());
        let by_run = store.usage_summary(Some("s_1"), Some("r_1")).await.unwrap();
        assert_eq!(by_run.len(), 3);
    }

    #[tokio::test]
    async fn run_spent_tokens_sums_input_and_output() {
        let store = store();
        store
            .record_usage(record("executor", true, 100, 20))
            .await
            .unwrap();
        store
            .record_usage(record("compactor", true, 30, 5))
            .await
            .unwrap();
        assert_eq!(store.run_spent_tokens("r_1").await.unwrap(), 155);
        assert_eq!(store.run_spent_tokens("r_missing").await.unwrap(), 0);
    }

    #[test]
    fn local_share_handles_empty_summary() {
        assert_eq!(local_share_percent(&[]), (0.0, 0.0));
    }
}
