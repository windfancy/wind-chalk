//! 角色绑定（`role_bindings`）与设置项（`config_kv` + 注册表默认）的仓储（§4.2 / §6.3）。

use rusqlite::{Connection, OptionalExtension, params};

use wc_core::roles::{Role, RoleBinding, validate_bindings};
use wc_core::settings;

use crate::store_channel::SqliteStore;
use crate::{Result, StoreError};

impl SqliteStore {
    /// 列出全部角色绑定（按角色枚举顺序）。
    pub async fn list_role_bindings(&self) -> Result<Vec<RoleBinding>> {
        self.db().run(|conn| list_bindings_sync(conn, None)).await
    }

    /// 取单个角色的绑定。
    pub async fn role_binding(&self, role: Role) -> Result<Option<RoleBinding>> {
        self.db()
            .run(move |conn| Ok(list_bindings_sync(conn, Some(role))?.into_iter().next()))
            .await
    }

    /// 整体替换角色绑定（先校验 profile 存在与参数合法，校验失败返回 `Invalid`）。
    pub async fn replace_role_bindings(&self, bindings: Vec<RoleBinding>) -> Result<()> {
        self.db()
            .run(move |conn| {
                let profiles = {
                    let mut statement = conn.prepare(
                        "SELECT id, name, protocol, preset, base_url, model, api_key_cipher, api_key_env,
                                context_window, model_max_context, max_output, temperature, thinking,
                                params_json, timeouts_json, concurrency, caps_json, enabled
                         FROM model_profiles",
                    )?;
                    let rows = statement.query_map([], row_to_profile_for_validation)?;
                    let mut profiles = Vec::new();
                    for row in rows {
                        profiles.push(row?);
                    }
                    profiles
                };

                let problems = validate_bindings(&bindings, &profiles);
                if !problems.is_empty() {
                    let detail = problems
                        .iter()
                        .map(|problem| format!("{}: {}", problem.field, problem.message))
                        .collect::<Vec<_>>()
                        .join("; ");
                    return Err(StoreError::Invalid(detail));
                }

                let transaction = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                transaction.execute("DELETE FROM role_bindings", [])?;
                let now = wc_core::clock::now_rfc3339();
                for binding in &bindings {
                    let profile_id: Option<i64> = transaction
                        .query_row(
                            "SELECT id FROM model_profiles WHERE name = ?1 COLLATE NOCASE",
                            params![binding.profile.trim()],
                            |row| row.get(0),
                        )
                        .optional()?;
                    let Some(profile_id) = profile_id else {
                        return Err(StoreError::Invalid(format!(
                            "profile 不存在: {}",
                            binding.profile
                        )));
                    };
                    transaction.execute(
                        "INSERT INTO role_bindings(role, profile_id, temperature, max_output, thinking,
                                                   fallbacks_json, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![
                            binding.role.as_str(),
                            profile_id,
                            binding.temperature,
                            binding.max_output,
                            binding.thinking,
                            serde_json::to_string(&binding.fallbacks).unwrap_or_else(|_| "[]".into()),
                            now,
                        ],
                    )?;
                }
                transaction.commit()?;
                Ok(())
            })
            .await
    }

    /// 读全部设置项（注册表默认 + DB 覆盖），返回 `(key, value, source)`，`source ∈ {db, default}`。
    pub async fn settings_snapshot(&self) -> Result<Vec<(String, serde_json::Value, String)>> {
        let overrides = self.db().run(read_config_overrides).await?;
        let mut snapshot = Vec::new();
        for spec in settings::SETTINGS {
            match overrides.iter().find(|(key, _)| key == spec.key) {
                Some((_, value)) => {
                    snapshot.push((spec.key.to_string(), value.clone(), "db".into()))
                }
                None => snapshot.push((spec.key.to_string(), (spec.default)(), "default".into())),
            }
        }
        Ok(snapshot)
    }

    /// 读单个设置值（DB 覆盖 > 注册表默认）；DB 中损坏或类型不符的覆盖值回退默认并记 warn。
    pub async fn setting_value(&self, key: &str) -> Result<serde_json::Value> {
        let key = key.to_string();
        let stored = self.get_config(&format!("setting:{key}")).await?;
        if let Some(text) = stored {
            match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(value) if settings::validate(&key, &value).is_ok() => return Ok(value),
                Ok(_) => tracing::warn!(key = %key, "设置覆盖值不合法，回退默认值"),
                Err(error) => {
                    tracing::warn!(key = %key, %error, "设置覆盖值不是合法 JSON，回退默认值")
                }
            }
        }
        Ok(settings::default_value(&key).unwrap_or(serde_json::Value::Null))
    }

    /// 写一批设置项（单事务；先全部校验通过再批量 upsert，任何非法项整体拒绝）。
    pub async fn set_settings(&self, patch: Vec<(String, serde_json::Value)>) -> Result<()> {
        let problems = settings::validate_patch(&patch);
        if !problems.is_empty() {
            let detail = problems
                .iter()
                .map(|problem| format!("{}: {}", problem.field, problem.message))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(StoreError::Invalid(detail));
        }
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                let transaction = conn.transaction_with_behavior(
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                for (key, value) in &patch {
                    let value_json = serde_json::to_string(value).map_err(|error| {
                        StoreError::Invalid(format!("设置值不是合法 JSON: {error}"))
                    })?;
                    transaction.execute(
                        "INSERT INTO config_kv(key, value_json, updated_at) VALUES (?1, ?2, ?3)
                         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                        params![format!("setting:{key}"), value_json, now],
                    )?;
                }
                transaction.commit()?;
                Ok(())
            })
            .await
    }

    /// 只列出 DB 中的设置覆盖项（不含注册表默认值）。
    pub async fn settings_overrides(&self) -> Result<Vec<(String, serde_json::Value)>> {
        self.db().run(read_config_overrides).await
    }

    /// 删除设置覆盖项（恢复注册表默认）；`keys` 为空 = 清空全部设置覆盖。
    pub async fn reset_settings(&self, keys: &[String]) -> Result<()> {
        let keys: Vec<String> = keys.to_vec();
        self.db()
            .run(move |conn| {
                if keys.is_empty() {
                    conn.execute("DELETE FROM config_kv WHERE key LIKE 'setting:%'", [])?;
                } else {
                    for key in &keys {
                        conn.execute(
                            "DELETE FROM config_kv WHERE key = ?1",
                            params![format!("setting:{key}")],
                        )?;
                    }
                }
                Ok(())
            })
            .await
    }
}

fn read_config_overrides(conn: &mut Connection) -> Result<Vec<(String, serde_json::Value)>> {
    let mut statement =
        conn.prepare("SELECT key, value_json FROM config_kv WHERE key LIKE 'setting:%'")?;
    let rows = statement.query_map([], |row| {
        let key: String = row.get(0)?;
        let value: String = row.get(1)?;
        Ok((key, value))
    })?;
    let mut overrides = Vec::new();
    for row in rows {
        let (key, value) = row?;
        let key = key.trim_start_matches("setting:").to_string();
        if settings::spec(&key).is_none() {
            continue;
        }
        let parsed = match serde_json::from_str::<serde_json::Value>(&value) {
            Ok(parsed) => parsed,
            Err(error) => {
                tracing::warn!(key = %key, %error, "忽略损坏的设置覆盖值（不是合法 JSON）");
                continue;
            }
        };
        if let Err(problem) = settings::validate(&key, &parsed) {
            tracing::warn!(key = %key, message = %problem.message, "忽略不合法设置覆盖值，保留默认值");
            continue;
        }
        overrides.push((key, parsed));
    }
    Ok(overrides)
}

fn list_bindings_sync(conn: &Connection, only: Option<Role>) -> Result<Vec<RoleBinding>> {
    let mut statement = conn.prepare(
        "SELECT rb.role, mp.name, rb.temperature, rb.max_output, rb.thinking, rb.fallbacks_json
         FROM role_bindings rb JOIN model_profiles mp ON mp.id = rb.profile_id",
    )?;
    let rows = statement.query_map([], |row| {
        let role_text: String = row.get(0)?;
        let profile: String = row.get(1)?;
        let temperature: Option<f64> = row.get(2)?;
        let max_output: Option<u32> = row.get(3)?;
        let thinking: Option<String> = row.get(4)?;
        let fallbacks_json: Option<String> = row.get(5)?;
        Ok((
            role_text,
            profile,
            temperature,
            max_output,
            thinking,
            fallbacks_json,
        ))
    })?;

    let mut bindings = Vec::new();
    for row in rows {
        let (role_text, profile, temperature, max_output, thinking, fallbacks_json) = row?;
        let Some(role) = Role::parse(&role_text) else {
            continue;
        };
        if let Some(wanted) = only
            && wanted != role
        {
            continue;
        }
        let fallbacks: Vec<String> = fallbacks_json
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        bindings.push(RoleBinding {
            role,
            profile,
            temperature,
            max_output,
            thinking,
            fallbacks,
        });
    }
    bindings.sort_by_key(|binding| {
        Role::ALL
            .iter()
            .position(|role| *role == binding.role)
            .unwrap_or(usize::MAX)
    });
    Ok(bindings)
}

/// 校验用的轻量 profile 读取（复用 profiles.rs 的列布局，避免两处 SQL 漂移）。
fn row_to_profile_for_validation(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<wc_core::ModelProfile> {
    let id: i64 = row.get(0)?;
    Ok(profile_from_row(row, id))
}

fn profile_from_row(row: &rusqlite::Row<'_>, id: i64) -> wc_core::ModelProfile {
    let protocol_text: String = row.get(2).unwrap_or_default();
    let params_json: Option<String> = row.get(13).unwrap_or(None);
    let timeouts_json: Option<String> = row.get(14).unwrap_or(None);
    let caps_json: Option<String> = row.get(16).unwrap_or(None);
    let cipher: Option<Vec<u8>> = row.get(6).unwrap_or(None);
    let api_key_env: Option<String> = row.get(7).unwrap_or(None);
    wc_core::ModelProfile {
        id,
        name: row.get(1).unwrap_or_default(),
        protocol: wc_core::Protocol::parse(&protocol_text).unwrap_or(wc_core::Protocol::OpenAi),
        preset: row.get(3).unwrap_or(None),
        base_url: row.get(4).unwrap_or_default(),
        model: row.get(5).unwrap_or_default(),
        has_key: cipher.is_some() || api_key_env.is_some(),
        api_key_env,
        context_window: row.get(8).unwrap_or(None),
        model_max_context: row.get(9).unwrap_or(None),
        max_output: row.get(10).unwrap_or(None),
        temperature: row.get(11).unwrap_or(None),
        thinking: row.get(12).unwrap_or(None),
        params: params_json
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| serde_json::json!({})),
        timeouts: timeouts_json.and_then(|text| serde_json::from_str(&text).ok()),
        concurrency: row.get(15).unwrap_or(None),
        caps: caps_json
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default(),
        enabled: row.get::<_, i64>(17).unwrap_or(1) != 0,
        pricing: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::migrations;
    use crate::secrets::SecretBox;
    use wc_core::profile::{Caps, ProfileInput, Protocol};

    fn store() -> (SqliteStore, SecretBox) {
        let db = Db::open_in_memory().unwrap();
        db.run_sync(|conn| {
            migrations::apply(conn)?;
            Ok(())
        })
        .unwrap();
        (SqliteStore::new(db), SecretBox::new(&[5u8; 32]))
    }

    fn input(name: &str) -> ProfileInput {
        ProfileInput {
            name: name.into(),
            protocol: Protocol::OpenAi,
            preset: None,
            base_url: "https://api.example.com/v1".into(),
            model: "m".into(),
            api_key: None,
            api_key_env: None,
            context_window: Some(32_000),
            model_max_context: Some(32_000),
            max_output: None,
            temperature: None,
            thinking: None,
            params: serde_json::json!({}),
            timeouts: None,
            concurrency: None,
            caps: Caps {
                cache: wc_core::profile::CacheMode::Automatic,
                ..Caps::default()
            },
            enabled: true,
            pricing: None,
        }
    }

    #[tokio::test]
    async fn bindings_round_trip_and_replace_atomically() {
        let (store, secrets) = store();
        store.create_profile(input("pro"), &secrets).await.unwrap();
        store
            .create_profile(input("cheap"), &secrets)
            .await
            .unwrap();

        let bindings = vec![
            RoleBinding {
                role: Role::Executor,
                profile: "pro".into(),
                temperature: Some(0.2),
                max_output: Some(4096),
                thinking: None,
                fallbacks: vec![],
            },
            RoleBinding {
                role: Role::Compactor,
                profile: "cheap".into(),
                temperature: Some(0.0),
                max_output: Some(2048),
                thinking: None,
                fallbacks: vec!["pro".into()],
            },
        ];
        store.replace_role_bindings(bindings.clone()).await.unwrap();

        let stored = store.list_role_bindings().await.unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].role, Role::Executor, "应按角色枚举顺序返回");
        assert_eq!(stored[0].profile, "pro");
        assert_eq!(stored[0].temperature, Some(0.2));
        let compactor = store.role_binding(Role::Compactor).await.unwrap().unwrap();
        assert_eq!(compactor.fallbacks, vec!["pro".to_string()]);

        // 整体替换：只留一条
        store
            .replace_role_bindings(vec![bindings[0].clone()])
            .await
            .unwrap();
        assert_eq!(store.list_role_bindings().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn invalid_binding_is_rejected_without_changing_existing_rows() {
        let (store, secrets) = store();
        store.create_profile(input("pro"), &secrets).await.unwrap();
        store
            .replace_role_bindings(vec![RoleBinding {
                role: Role::Executor,
                profile: "pro".into(),
                temperature: None,
                max_output: None,
                thinking: None,
                fallbacks: vec![],
            }])
            .await
            .unwrap();

        let bad = RoleBinding {
            role: Role::Planner,
            profile: "ghost".into(),
            temperature: None,
            max_output: None,
            thinking: None,
            fallbacks: vec![],
        };
        let error = store.replace_role_bindings(vec![bad]).await.unwrap_err();
        assert!(matches!(error, StoreError::Invalid(_)), "{error}");
        assert_eq!(
            store.list_role_bindings().await.unwrap().len(),
            1,
            "失败不应清掉旧绑定"
        );
    }

    #[tokio::test]
    async fn settings_snapshot_merges_defaults_and_db_overrides() {
        let (store, _) = store();
        let snapshot = store.settings_snapshot().await.unwrap();
        let percent = snapshot
            .iter()
            .find(|(key, _, _)| key == "context.compaction.percent")
            .unwrap();
        assert_eq!(percent.1, serde_json::json!(80));
        assert_eq!(percent.2, "default");
        assert_eq!(snapshot.len(), wc_core::settings::SETTINGS.len());

        store
            .set_settings(vec![(
                "context.compaction.percent".into(),
                serde_json::json!(70),
            )])
            .await
            .unwrap();
        let snapshot = store.settings_snapshot().await.unwrap();
        let percent = snapshot
            .iter()
            .find(|(key, _, _)| key == "context.compaction.percent")
            .unwrap();
        assert_eq!(percent.1, serde_json::json!(70));
        assert_eq!(percent.2, "db");
        assert_eq!(
            store
                .setting_value("context.compaction.percent")
                .await
                .unwrap(),
            serde_json::json!(70)
        );
        // 未覆盖的键仍回默认
        assert_eq!(
            store.setting_value("tools.digest_enabled").await.unwrap(),
            serde_json::json!(false)
        );
    }
}
