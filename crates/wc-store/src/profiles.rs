//! 模型 Profile 的 SQLite 仓储（§4.1）。
//!
//! 明文 API key 只在这里进出：写入前用 [`SecretBox`] 加密，读出只在 `api_key_for`
//! 这一处解密。列表/详情接口永远只给 `has_key`。

use rusqlite::{Connection, OptionalExtension, params};

use wc_core::profile::{ACTIVE_PROFILE_KEY, Caps, ModelProfile, ProfileInput, Protocol, Timeouts};

use crate::secrets::SecretBox;
use crate::store_channel::SqliteStore;
use crate::{Result, StoreError};

const COLUMNS: &str = "id, name, protocol, preset, base_url, model, api_key_cipher, api_key_env, \
     context_window, model_max_context, max_output, temperature, thinking, params_json, \
     timeouts_json, concurrency, caps_json, enabled";

fn row_to_profile(row: &rusqlite::Row<'_>) -> rusqlite::Result<ModelProfile> {
    let protocol_text: String = row.get(2)?;
    let params_json: Option<String> = row.get(13)?;
    let timeouts_json: Option<String> = row.get(14)?;
    let caps_json: Option<String> = row.get(16)?;
    let cipher: Option<Vec<u8>> = row.get(6)?;
    let api_key_env: Option<String> = row.get(7)?;

    Ok(ModelProfile {
        id: row.get(0)?,
        name: row.get(1)?,
        protocol: Protocol::parse(&protocol_text).unwrap_or(Protocol::OpenAi),
        preset: row.get(3)?,
        base_url: row.get(4)?,
        model: row.get(5)?,
        has_key: cipher.is_some() || api_key_env.is_some(),
        api_key_env,
        context_window: row.get(8)?,
        model_max_context: row.get(9)?,
        max_output: row.get(10)?,
        temperature: row.get(11)?,
        thinking: row.get(12)?,
        params: params_json
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| serde_json::json!({})),
        timeouts: timeouts_json.and_then(|text| serde_json::from_str(&text).ok()),
        concurrency: row.get(15)?,
        caps: caps_json
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default(),
        enabled: row.get::<_, i64>(17)? != 0,
    })
}

impl SqliteStore {
    /// 列出全部 profile（按名称排序）。
    pub async fn list_profiles(&self) -> Result<Vec<ModelProfile>> {
        self.db()
            .run(|conn| {
                let sql =
                    format!("SELECT {COLUMNS} FROM model_profiles ORDER BY name COLLATE NOCASE");
                let mut statement = conn.prepare(&sql)?;
                let rows = statement.query_map([], row_to_profile)?;
                let mut profiles = Vec::new();
                for row in rows {
                    profiles.push(row?);
                }
                Ok(profiles)
            })
            .await
    }

    /// 按 id 取一个 profile。
    pub async fn get_profile(&self, id: i64) -> Result<Option<ModelProfile>> {
        self.db().run(move |conn| get_profile_sync(conn, id)).await
    }

    /// 按名称取一个 profile。
    pub async fn get_profile_by_name(&self, name: &str) -> Result<Option<ModelProfile>> {
        let name = name.to_string();
        self.db()
            .run(move |conn| {
                let sql = format!("SELECT {COLUMNS} FROM model_profiles WHERE name = ?1");
                conn.query_row(&sql, params![name], row_to_profile)
                    .optional()
                    .map_err(StoreError::from)
            })
            .await
    }

    /// 创建 profile（调用方负责先用 `ProfileInput::validate` 校验）。
    pub async fn create_profile(
        &self,
        input: ProfileInput,
        secrets: &SecretBox,
    ) -> Result<ModelProfile> {
        let cipher = encrypt_api_key(&input.api_key, secrets)?;
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                if profile_name_exists(conn, &input.name, None)? {
                    return Err(StoreError::Migration(format!(
                        "同名 profile 已存在: {}",
                        input.name
                    )));
                }
                conn.execute(
                    "INSERT INTO model_profiles(name, protocol, preset, base_url, model, api_key_cipher,
                                                api_key_env, context_window, model_max_context, max_output,
                                                temperature, thinking, params_json, timeouts_json, concurrency,
                                                caps_json, enabled, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?18)",
                    params![
                        input.name.trim(),
                        input.protocol.as_str(),
                        input.preset,
                        input.base_url.trim(),
                        input.model.trim(),
                        cipher,
                        input.api_key_env,
                        input.context_window,
                        input.model_max_context,
                        input.max_output,
                        input.temperature,
                        input.thinking,
                        serde_json::to_string(&input.params).unwrap_or_else(|_| "{}".into()),
                        input
                            .timeouts
                            .map(|t| serde_json::to_string(&t).unwrap_or_default()),
                        input.concurrency,
                        serde_json::to_string(&input.caps).unwrap_or_else(|_| "{}".into()),
                        i64::from(input.enabled),
                        now,
                    ],
                )?;
                let id = conn.last_insert_rowid();
                get_profile_sync(conn, id)?.ok_or_else(|| StoreError::Migration("新建 profile 读不回".into()))
            })
            .await
    }

    /// 更新 profile。`api_key` 为 `None` 时保持原密文不变。
    pub async fn update_profile(
        &self,
        id: i64,
        input: ProfileInput,
        secrets: &SecretBox,
    ) -> Result<ModelProfile> {
        let cipher_update = encrypt_api_key(&input.api_key, secrets)?;
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                if profile_name_exists(conn, &input.name, Some(id))? {
                    return Err(StoreError::Migration(format!(
                        "同名 profile 已存在: {}",
                        input.name
                    )));
                }
                let existing: Option<Option<Vec<u8>>> = conn
                    .query_row(
                        "SELECT api_key_cipher FROM model_profiles WHERE id = ?1",
                        params![id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(existing_cipher) = existing else {
                    return Err(StoreError::SessionNotFound(format!("profile {id}")));
                };
                let cipher = match cipher_update {
                    Some(cleared_or_new) => cleared_or_new,
                    None => existing_cipher,
                };

                let changed = conn.execute(
                    "UPDATE model_profiles SET name = ?2, protocol = ?3, preset = ?4, base_url = ?5,
                        model = ?6, api_key_cipher = ?7, api_key_env = ?8, context_window = ?9,
                        model_max_context = ?10, max_output = ?11, temperature = ?12, thinking = ?13,
                        params_json = ?14, timeouts_json = ?15, concurrency = ?16, caps_json = ?17,
                        enabled = ?18, updated_at = ?19
                     WHERE id = ?1",
                    params![
                        id,
                        input.name.trim(),
                        input.protocol.as_str(),
                        input.preset,
                        input.base_url.trim(),
                        input.model.trim(),
                        cipher,
                        input.api_key_env,
                        input.context_window,
                        input.model_max_context,
                        input.max_output,
                        input.temperature,
                        input.thinking,
                        serde_json::to_string(&input.params).unwrap_or_else(|_| "{}".into()),
                        input
                            .timeouts
                            .map(|t| serde_json::to_string(&t).unwrap_or_default()),
                        input.concurrency,
                        serde_json::to_string(&input.caps).unwrap_or_else(|_| "{}".into()),
                        i64::from(input.enabled),
                        now,
                    ],
                )?;
                if changed == 0 {
                    return Err(StoreError::SessionNotFound(format!("profile {id}")));
                }
                get_profile_sync(conn, id)?.ok_or_else(|| StoreError::Migration("更新后读不回".into()))
            })
            .await
    }

    /// 删除 profile；返回是否真的删掉了。
    pub async fn delete_profile(&self, id: i64) -> Result<bool> {
        self.db()
            .run(move |conn| {
                let changed =
                    conn.execute("DELETE FROM model_profiles WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    /// 取出某个 profile 的明文 API key（密文优先，其次 `api_key_env`）。
    pub async fn api_key_for(&self, id: i64, secrets: &SecretBox) -> Result<Option<String>> {
        let found: Option<(Option<Vec<u8>>, Option<String>)> = self
            .db()
            .run(move |conn| {
                conn.query_row(
                    "SELECT api_key_cipher, api_key_env FROM model_profiles WHERE id = ?1",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(StoreError::from)
            })
            .await?;

        let Some((cipher, env_name)) = found else {
            return Err(StoreError::SessionNotFound(format!("profile {id}")));
        };
        if let Some(blob) = cipher {
            return Ok(Some(secrets.decrypt(&blob)?));
        }
        if let Some(env_name) = env_name
            && !env_name.trim().is_empty()
        {
            return Ok(std::env::var(env_name.trim()).ok());
        }
        Ok(None)
    }

    /// 当前激活 profile 的名称（M1 的单模型路径）。
    pub async fn active_profile_name(&self) -> Result<Option<String>> {
        let value = self.get_config(ACTIVE_PROFILE_KEY).await?;
        Ok(value
            .as_deref()
            .and_then(|text| serde_json::from_str::<String>(text).ok()))
    }

    /// 全部已激活 profile 名（多模型同时激活；旧数据只有 `active_profile` 时兑底成单个）。
    pub async fn active_profile_names(&self) -> Result<Vec<String>> {
        if let Some(value) = self.get_config("active_profiles").await?
            && let Ok(mut names) = serde_json::from_str::<Vec<String>>(&value)
        {
            names.retain(|name| !name.trim().is_empty());
            if !names.is_empty() {
                return Ok(names);
            }
        }
        Ok(self.active_profile_name().await?.into_iter().collect())
    }

    /// 设置多模型激活列表（`default` 为默认/主激活 profile；列表为空时清空激活）。
    pub async fn set_active_profile_names(
        &self,
        names: &[String],
        default: Option<&str>,
    ) -> Result<()> {
        let mut unique: Vec<String> = Vec::new();
        for name in names {
            let name = name.trim();
            if !name.is_empty() && !unique.iter().any(|item| item == name) {
                unique.push(name.to_string());
            }
        }
        self.set_config("active_profiles", &serde_json::json!(unique))
            .await?;
        let default = default
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .or_else(|| unique.first().cloned());
        self.set_config(
            ACTIVE_PROFILE_KEY,
            &serde_json::json!(default.unwrap_or_default()),
        )
        .await
    }

    /// 设置当前激活 profile（空字符串 = 清除）。
    pub async fn set_active_profile(&self, name: Option<&str>) -> Result<()> {
        match name {
            Some(name) if !name.trim().is_empty() => {
                self.set_config("active_profiles", &serde_json::json!([name.trim()]))
                    .await?;
                self.set_config(ACTIVE_PROFILE_KEY, &serde_json::json!(name.trim()))
                    .await
            }
            _ => {
                self.set_config("active_profiles", &serde_json::json!([]))
                    .await?;
                self.set_config(ACTIVE_PROFILE_KEY, &serde_json::json!(""))
                    .await
            }
        }
    }

    /// 读一个 `config_kv` 条目（返回原始 JSON 文本）。
    pub async fn get_config(&self, key: &str) -> Result<Option<String>> {
        let key = key.to_string();
        self.db()
            .run(move |conn| {
                let value: Option<String> = conn
                    .query_row(
                        "SELECT value_json FROM config_kv WHERE key = ?1",
                        params![key],
                        |row| row.get(0),
                    )
                    .optional()?;
                Ok(value)
            })
            .await
    }

    /// 写一个 `config_kv` 条目。
    pub async fn set_config(&self, key: &str, value: &serde_json::Value) -> Result<()> {
        let key = key.to_string();
        let value_json = serde_json::to_string(value)
            .map_err(|error| StoreError::Migration(format!("配置值不是 JSON: {error}")))?;
        let now = wc_core::clock::now_rfc3339();
        self.db()
            .run(move |conn| {
                conn.execute(
                    "INSERT INTO config_kv(key, value_json, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                    params![key, value_json, now],
                )?;
                Ok(())
            })
            .await
    }
}

pub(crate) fn get_profile_sync(conn: &Connection, id: i64) -> Result<Option<ModelProfile>> {
    let sql = format!("SELECT {COLUMNS} FROM model_profiles WHERE id = ?1");
    Ok(conn
        .query_row(&sql, params![id], row_to_profile)
        .optional()?)
}

fn profile_name_exists(conn: &Connection, name: &str, except_id: Option<i64>) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM model_profiles WHERE name = ?1 AND (?2 IS NULL OR id <> ?2)",
        params![name.trim(), except_id],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// 把输入里的 `api_key` 变成密文：`None` → 不改（返回 `None`）；`Some("")` → 清除（返回 `Some(None)`）。
fn encrypt_api_key(
    api_key: &Option<String>,
    secrets: &SecretBox,
) -> Result<Option<Option<Vec<u8>>>> {
    match api_key {
        None => Ok(None),
        Some(text) if text.trim().is_empty() => Ok(Some(None)),
        Some(text) => Ok(Some(Some(secrets.encrypt(text.trim())?))),
    }
}

/// 解析 `caps_json` / `timeouts_json` 的辅助（API 层复用）。
pub fn caps_from_json(text: Option<&str>) -> Caps {
    text.and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default()
}

/// 解析 timeouts JSON。
pub fn timeouts_from_json(text: Option<&str>) -> Option<Timeouts> {
    text.and_then(|raw| serde_json::from_str(raw).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::migrations;

    fn store() -> (SqliteStore, SecretBox) {
        let db = Db::open_in_memory().unwrap();
        db.run_sync(|conn| {
            migrations::apply(conn)?;
            Ok(())
        })
        .unwrap();
        (SqliteStore::new(db), SecretBox::new(&[9u8; 32]))
    }

    fn cloud_input(name: &str) -> ProfileInput {
        ProfileInput {
            name: name.into(),
            protocol: Protocol::OpenAi,
            preset: None,
            base_url: "https://api.example.com/v1".into(),
            model: "example-model".into(),
            api_key: Some("sk-secret-123456".into()),
            api_key_env: None,
            context_window: Some(128_000),
            model_max_context: Some(128_000),
            max_output: Some(4096),
            temperature: Some(0.2),
            thinking: None,
            params: serde_json::json!({}),
            timeouts: None,
            concurrency: None,
            caps: Caps {
                cache: wc_core::profile::CacheMode::Automatic,
                ..Caps::default()
            },
            enabled: true,
        }
    }

    #[tokio::test]
    async fn create_read_update_delete_round_trip() {
        let (store, secrets) = store();
        let created = store
            .create_profile(cloud_input("cloud"), &secrets)
            .await
            .unwrap();
        assert!(created.has_key);
        assert_eq!(created.name, "cloud");

        let listed = store.list_profiles().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, created.id);

        // 更新时 api_key = None → 密钥保持不变
        let mut input = cloud_input("cloud");
        input.api_key = None;
        input.temperature = Some(0.7);
        let updated = store
            .update_profile(created.id, input, &secrets)
            .await
            .unwrap();
        assert_eq!(updated.temperature, Some(0.7));
        assert_eq!(
            store
                .api_key_for(created.id, &secrets)
                .await
                .unwrap()
                .as_deref(),
            Some("sk-secret-123456")
        );

        assert!(store.delete_profile(created.id).await.unwrap());
        assert!(store.list_profiles().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn api_key_is_stored_encrypted_and_never_in_profile() {
        let (store, secrets) = store();
        let created = store
            .create_profile(cloud_input("cloud"), &secrets)
            .await
            .unwrap();

        // 库里的字节不是明文
        let blob: Vec<u8> = store
            .db()
            .run(move |conn| {
                Ok(conn.query_row(
                    "SELECT api_key_cipher FROM model_profiles WHERE id = ?1",
                    params![created.id],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap();
        assert!(
            !blob.windows(7).any(|w| w == b"sk-secr"),
            "密文里不应出现明文前缀"
        );

        // 对外序列化不含明文
        let json = serde_json::to_string(&created).unwrap();
        assert!(!json.contains("sk-secret-123456"), "{json}");
        assert!(json.contains("\"has_key\":true"));
    }

    #[tokio::test]
    async fn update_can_clear_the_key() {
        let (store, secrets) = store();
        let created = store
            .create_profile(cloud_input("cloud"), &secrets)
            .await
            .unwrap();
        let mut input = cloud_input("cloud");
        input.api_key = Some(String::new());
        let updated = store
            .update_profile(created.id, input, &secrets)
            .await
            .unwrap();
        assert!(!updated.has_key);
        assert!(
            store
                .api_key_for(created.id, &secrets)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn duplicate_name_is_rejected() {
        let (store, secrets) = store();
        store
            .create_profile(cloud_input("dup"), &secrets)
            .await
            .unwrap();
        let error = store
            .create_profile(cloud_input("dup"), &secrets)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("同名 profile"), "{error}");
    }

    #[tokio::test]
    async fn env_reference_supplies_key_when_no_cipher() {
        let (store, secrets) = store();
        let mut input = cloud_input("env-based");
        input.api_key = None;
        input.api_key_env = Some("WC_TEST_API_KEY".into());
        let created = store.create_profile(input, &secrets).await.unwrap();
        assert!(created.has_key);

        // 安全：只读环境变量，不回传明文到 profile
        // SAFETY: 测试单线程内设置，名称唯一。
        unsafe { std::env::set_var("WC_TEST_API_KEY", "sk-from-env") };
        let key = store.api_key_for(created.id, &secrets).await.unwrap();
        assert_eq!(key.as_deref(), Some("sk-from-env"));
        unsafe { std::env::remove_var("WC_TEST_API_KEY") };
    }

    #[tokio::test]
    async fn active_profile_is_persisted_in_config_kv() {
        let (store, _) = store();
        assert!(store.active_profile_name().await.unwrap().is_none());
        store.set_active_profile(Some("cloud")).await.unwrap();
        assert_eq!(
            store.active_profile_name().await.unwrap().as_deref(),
            Some("cloud")
        );
        store.set_active_profile(None).await.unwrap();
        let name = store.active_profile_name().await.unwrap();
        assert!(name.is_none() || name.as_deref() == Some(""), "{name:?}");
    }

    #[tokio::test]
    async fn wrong_master_key_cannot_decrypt_stored_key() {
        let (store, secrets) = store();
        let created = store
            .create_profile(cloud_input("cloud"), &secrets)
            .await
            .unwrap();
        let other = SecretBox::new(&[1u8; 32]);
        let error = store.api_key_for(created.id, &other).await.unwrap_err();
        assert_eq!(error.code(), wc_core::ErrorCode::KeyMismatch);
    }
}
