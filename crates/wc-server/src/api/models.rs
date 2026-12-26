//! 由 `api.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// `GET /api/model-profiles`
pub async fn list_profiles(State(state): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    let profiles = state.store.list_profiles().await.map_err(HttpError::from)?;
    let active = state
        .store
        .active_profile_name()
        .await
        .map_err(HttpError::from)?
        .filter(|name| !name.trim().is_empty());
    let active_names = state
        .store
        .active_profile_names()
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({
        "profiles": profiles,
        "active": active,
        "active_names": active_names,
    })))
}

/// `POST /api/model-profiles`
pub async fn create_profile(
    State(state): State<Arc<AppState>>,
    Json(input): Json<ProfileInput>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let min_local_context_window = settings_map(&state)
        .await
        .map(|settings| {
            wc_core::settings::int_or(
                settings.get("executor.local_min_context_window"),
                "executor.local_min_context_window",
            )
            .max(1) as u32
        })
        .unwrap_or(wc_core::profile::LOCAL_MIN_CONTEXT_WINDOW);
    let problems = input.validate_with_min_window(min_local_context_window);
    if !problems.is_empty() {
        return Err(validation(problems));
    }
    let profile = state
        .store
        .create_profile(input, &state.secrets)
        .await
        .map_err(profile_store_error)?;
    Ok((StatusCode::CREATED, Json(json!({ "profile": profile }))))
}

/// `PATCH /api/model-profiles/{id}`
pub async fn update_profile(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<ProfileInput>,
) -> Result<Json<Value>, HttpError> {
    let min_local_context_window = settings_map(&state)
        .await
        .map(|settings| {
            wc_core::settings::int_or(
                settings.get("executor.local_min_context_window"),
                "executor.local_min_context_window",
            )
            .max(1) as u32
        })
        .unwrap_or(wc_core::profile::LOCAL_MIN_CONTEXT_WINDOW);
    let problems = input.validate_with_min_window(min_local_context_window);
    if !problems.is_empty() {
        return Err(validation(problems));
    }
    let profile = state
        .store
        .update_profile(id, input, &state.secrets)
        .await
        .map_err(profile_store_error)?;
    Ok(Json(json!({ "profile": profile })))
}

/// `DELETE /api/model-profiles/{id}`
pub async fn delete_profile(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, HttpError> {
    let deleted = state
        .store
        .delete_profile(id)
        .await
        .map_err(HttpError::from)?;
    if !deleted {
        return Err(HttpError(ApiError::new(
            ErrorCode::NotFound,
            format!("profile 不存在: {id}"),
        )));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// `DELETE /api/model-profiles/{id}/cascade`：解绑所有角色/会话引用并删除 profile。
pub async fn delete_profile_cascade(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, HttpError> {
    let deleted = state
        .store
        .delete_profile_cascade(id)
        .await
        .map_err(HttpError::from)?;
    if !deleted {
        return Err(HttpError(ApiError::new(
            ErrorCode::NotFound,
            format!("profile 不存在: {id}"),
        )));
    }
    Ok(Json(json!({ "deleted": true, "unbound": true })))
}

/// `POST /api/model-profiles/{id}/test`
pub async fn test_profile(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, HttpError> {
    let profile = state
        .store
        .get_profile(id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("profile 不存在: {id}"),
            ))
        })?;
    let api_key = state
        .store
        .api_key_for(id, &state.secrets)
        .await
        .map_err(HttpError::from)?;
    let provider = build_provider(&profile, api_key)
        .map_err(|error| HttpError(ApiError::new(error.code(), error.summary())))?;
    let report = test_connectivity(&provider, &profile.model).await;
    Ok(Json(json!({ "report": report })))
}

/// `POST /api/model-profiles/{id}/activate`
pub async fn activate_profile(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, HttpError> {
    let profile = state
        .store
        .get_profile(id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("profile 不存在: {id}"),
            ))
        })?;
    // 多模型同时激活：把该 profile 加入激活集合，并设为默认（新会话/未绑定角色兑底）。
    let mut names = state
        .store
        .active_profile_names()
        .await
        .map_err(HttpError::from)?;
    if !names.iter().any(|name| name == &profile.name) {
        names.push(profile.name.clone());
    }
    state
        .store
        .set_active_profile_names(&names, Some(&profile.name))
        .await
        .map_err(HttpError::from)?;
    Ok(Json(
        json!({ "active": profile.name, "active_names": names }),
    ))
}

/// `DELETE /api/model-profiles/{id}/activate`：取消激活一个 profile（支持多模型同时激活）。
pub async fn deactivate_profile(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, HttpError> {
    let profile = state
        .store
        .get_profile(id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("profile 不存在: {id}"),
            ))
        })?;
    let current_default = state
        .store
        .active_profile_name()
        .await
        .map_err(HttpError::from)?;
    let mut names = state
        .store
        .active_profile_names()
        .await
        .map_err(HttpError::from)?;
    names.retain(|name| name != &profile.name);
    let default = match current_default.as_deref() {
        Some(name) if names.iter().any(|item| item == name) => Some(name.to_string()),
        _ => names.first().cloned(),
    };
    state
        .store
        .set_active_profile_names(&names, default.as_deref())
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({ "active": default, "active_names": names })))
}

// ---------------------------------------------------------------- 角色与设置（M2）

/// `PUT /api/roles` 的请求体。
#[derive(Debug, Deserialize)]
pub struct RolesBody {
    pub bindings: Vec<RoleBinding>,
}

/// `GET /api/roles`：当前绑定 + 可选的 profile 列表 + 每个角色解析出来的降级链。
pub async fn list_roles(State(state): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    let bindings = state
        .store
        .list_role_bindings()
        .await
        .map_err(HttpError::from)?;
    let profiles = state.store.list_profiles().await.map_err(HttpError::from)?;
    let active = state
        .store
        .active_profile_name()
        .await
        .map_err(HttpError::from)?;
    let active_names = state
        .store
        .active_profile_names()
        .await
        .map_err(HttpError::from)?;
    let available: Vec<String> = profiles
        .iter()
        .filter(|profile| profile.enabled)
        .map(|profile| profile.name.clone())
        .collect();

    let chains: Vec<Value> = Role::ALL
        .iter()
        .map(|role| {
            let chain =
                wc_core::roles::resolve_chain(*role, &bindings, active.as_deref(), &available);
            json!({
                "role": role.as_str(),
                "chain": chain.targets.iter().map(|target| target.profile.clone()).collect::<Vec<_>>(),
                "missing": chain.missing,
                "truncated": chain.truncated,
            })
        })
        .collect();

    Ok(Json(json!({
        "bindings": bindings,
        "profiles": profiles
            .iter()
            .map(|profile| json!({
                "name": profile.name,
                "model": profile.model,
                "protocol": profile.protocol.as_str(),
                "is_local": profile.is_local(),
                "enabled": profile.enabled,
                "context_window": profile.context_window,
                "has_key": profile.has_key,
            }))
            .collect::<Vec<_>>(),
        "active": active,
        "active_names": active_names,
        "roles": Role::ALL.iter().map(|role| role.as_str()).collect::<Vec<_>>(),
        "chains": chains,
    })))
}

/// `PUT /api/roles`：整体替换角色绑定（先逐项校验）。
pub async fn put_roles(
    State(state): State<Arc<AppState>>,
    Json(body): Json<RolesBody>,
) -> Result<Json<Value>, HttpError> {
    let profiles = state.store.list_profiles().await.map_err(HttpError::from)?;
    let problems = validate_bindings(&body.bindings, &profiles);
    if !problems.is_empty() {
        return Err(validation(problems));
    }
    state
        .store
        .replace_role_bindings(body.bindings)
        .await
        .map_err(profile_store_error)?;
    list_roles(State(state)).await
}

/// `GET /api/settings`：全部设置项（值 + 来源 + 默认值 + 范围 + 说明）。
pub async fn get_settings(State(state): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    let snapshot = state
        .store
        .settings_snapshot()
        .await
        .map_err(HttpError::from)?;
    let items: Vec<Value> = snapshot
        .iter()
        .map(|(key, value, source)| {
            let spec = settings::spec(key);
            json!({
                "key": key,
                "value": value,
                "source": source,
                "default": spec.map(|spec| (spec.default)()),
                "kind": match spec.map(|spec| spec.kind) {
                    Some(settings::SettingKind::Int) => "int",
                    Some(settings::SettingKind::Bool) => "bool",
                    Some(settings::SettingKind::Enum) => "enum",
                    _ => "str",
                },
                "min": spec.and_then(|spec| spec.min),
                "max": spec.and_then(|spec| spec.max),
                "values": spec.map(|spec| spec.values.to_vec()).unwrap_or_default(),
                "description": spec.map(|spec| spec.description).unwrap_or(""),
            })
        })
        .collect();
    Ok(Json(json!({ "items": items, "warnings": [] })))
}

/// 校验一个 settings 补丁对象（类型/范围 + 规则类 JSON 严格校验）。
fn validate_settings_patch(patch_obj: &serde_json::Map<String, Value>) -> Vec<FieldProblem> {
    let patch: Vec<(String, Value)> = patch_obj
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let mut problems = settings::validate_patch(&patch);
    if !problems.is_empty() {
        return problems;
    }
    // 规则类设置写入前严格校验（JSON 语法 + 正则可编译 + argv 非空）：
    // 不允许存进一个到运行时才默默 fail-closed 的坏配置。
    for key in ["tools.approval_rules", "tools.deny_rules"] {
        if let Some(Value::String(text)) = patch_obj.get(key)
            && let Err(message) = wc_tools::parse_rules_strict(text)
        {
            problems.push(FieldProblem::new(key, message));
        }
    }
    if let Some(Value::String(text)) = patch_obj.get("tools.disabled")
        && let Err(message) = parse_disabled_tools_strict(text)
    {
        problems.push(FieldProblem::new("tools.disabled", message));
    }
    if let Some(Value::String(text)) = patch_obj.get("tools.policies")
        && let Err(message) = wc_tools::parse_tool_policies_strict(text)
    {
        problems.push(FieldProblem::new("tools.policies", message));
    }
    if let Some(Value::String(text)) = patch_obj.get("tools.target_scope")
        && let Err(message) = wc_tools::TargetScope::parse_json(text)
    {
        problems.push(FieldProblem::new("tools.target_scope", message));
    }
    problems
}

/// `PUT /api/settings`：请求体 `{ "patch": { "key": value } }`（不存在的键拒绝）。
pub async fn put_settings(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let Some(patch_obj) = body.get("patch").and_then(|value| value.as_object()) else {
        return Err(validation(vec![FieldProblem::new(
            "patch",
            "请求体需要 patch 对象（{ \"patch\": { \"key\": value } }）",
        )]));
    };
    let problems = validate_settings_patch(patch_obj);
    if !problems.is_empty() {
        return Err(validation(problems));
    }
    let patch: Vec<(String, Value)> = patch_obj
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    state
        .store
        .set_settings(patch)
        .await
        .map_err(HttpError::from)?;
    get_settings(State(state)).await
}

/// `GET /api/settings/export`：导出 DB 中的设置覆盖项（不含密钥/模型 profile）。
pub async fn export_settings(State(state): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    let overrides = state
        .store
        .settings_overrides()
        .await
        .map_err(HttpError::from)?;
    let settings: serde_json::Map<String, Value> = overrides.into_iter().collect();
    Ok(Json(json!({
        "version": 1,
        "exported_at": wc_core::clock::now_rfc3339(),
        "settings": Value::Object(settings),
    })))
}

/// `POST /api/settings/import`：`{ settings: {..}, mode?: "merge"|"replace" }`。
///
/// 全量校验通过后才写入；任一键非法则整个请求拒绝、零改动。
pub async fn import_settings(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let Some(obj) = body.get("settings").and_then(Value::as_object) else {
        return Err(validation(vec![FieldProblem::new(
            "settings",
            "请求体需要 settings 对象（{ \"settings\": { \"key\": value } }）",
        )]));
    };
    let mode = body.get("mode").and_then(Value::as_str).unwrap_or("merge");
    if !matches!(mode, "merge" | "replace") {
        return Err(validation(vec![FieldProblem::new(
            "mode",
            "mode 只能是 merge 或 replace",
        )]));
    }
    if obj.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "settings",
            "settings 不能为空",
        )]));
    }
    let problems = validate_settings_patch(obj);
    if !problems.is_empty() {
        return Err(validation(problems));
    }
    let applied = obj.len();
    if mode == "replace" {
        state
            .store
            .reset_settings(&[])
            .await
            .map_err(HttpError::from)?;
    }
    let patch: Vec<(String, Value)> = obj
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    state
        .store
        .set_settings(patch)
        .await
        .map_err(HttpError::from)?;
    let mut payload = get_settings(State(state)).await?.0;
    if let Value::Object(ref mut map) = payload {
        map.insert(
            "imported".to_string(),
            json!({ "mode": mode, "applied": applied }),
        );
    }
    Ok(Json(payload))
}

/// `POST /api/settings/reset`：`{ keys?: [..] }`；不传 keys（或空数组）= 全部恢复默认。
pub async fn reset_settings(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let keys: Vec<String> = match body.get("keys") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut keys = Vec::new();
            for item in items {
                let Some(key) = item.as_str() else {
                    return Err(validation(vec![FieldProblem::new(
                        "keys",
                        "keys 必须是字符串数组",
                    )]));
                };
                keys.push(key.to_string());
            }
            keys
        }
        Some(_) => {
            return Err(validation(vec![FieldProblem::new(
                "keys",
                "keys 必须是字符串数组",
            )]));
        }
    };
    let unknown: Vec<FieldProblem> = keys
        .iter()
        .filter(|key| settings::spec(key).is_none())
        .map(|key| FieldProblem::new(key, format!("未知设置项: {key}")))
        .collect();
    if !unknown.is_empty() {
        return Err(validation(unknown));
    }
    state
        .store
        .reset_settings(&keys)
        .await
        .map_err(HttpError::from)?;
    get_settings(State(state)).await
}

/// 预设只允许改这些白名单键（不碰审批/硬拒规则、目标范围、模型与角色绑定）。
const PRESET_KEYS: &[&str] = &[
    "tools.allow_risk",
    "tools.turbo",
    "tools.target_scope_mode",
    "tools.approval_timeout_seconds",
    "loop.repeat_threshold",
    "loop.on_repeat",
    "escalation.enabled",
    "escalation.target",
    "planning.enabled",
    "memory.candidate_ttl_days",
    "memory.recall_min_score",
    "memory.auto_extract",
    "memory.scope_isolated_recall",
    "memory.planner_experience_tokens",
    "context.compaction.percent",
];

fn preset_patch(id: &str) -> Option<Vec<(String, Value)>> {
    match id {
        "default" => Some(
            PRESET_KEYS
                .iter()
                .map(|key| {
                    (
                        (*key).to_string(),
                        settings::default_value(key).unwrap_or(Value::Null),
                    )
                })
                .collect(),
        ),
        "strict_security" => {
            let overrides: Vec<(&str, Value)> = vec![
                ("tools.allow_risk", json!("low")),
                ("tools.turbo", json!(false)),
                ("tools.target_scope_mode", json!("deny")),
                ("tools.approval_timeout_seconds", json!(300)),
                ("loop.repeat_threshold", json!(2)),
                ("loop.on_repeat", json!("fail")),
                ("escalation.enabled", json!(false)),
                ("escalation.target", json!("pause")),
                ("memory.candidate_ttl_days", json!(14)),
                ("memory.auto_extract", json!(false)),
                ("memory.scope_isolated_recall", json!(true)),
                ("memory.planner_experience_tokens", json!(200)),
            ];
            Some(
                PRESET_KEYS
                    .iter()
                    .map(|key| {
                        let value = overrides
                            .iter()
                            .find(|(name, _)| name == key)
                            .map(|(_, value)| value.clone())
                            .unwrap_or_else(|| settings::default_value(key).unwrap_or(Value::Null));
                        ((*key).to_string(), value)
                    })
                    .collect(),
            )
        }
        _ => None,
    }
}

/// `GET /api/settings/presets`：内置预设列表（只含白名单键）。
pub async fn list_presets() -> Json<Value> {
    let defs = [
        (
            "default",
            "恢复默认",
            "白名单设置项恢复内置默认值（不触碰审批/硬拒规则、目标范围、模型与角色绑定）",
        ),
        (
            "strict_security",
            "严格安全",
            "工具风险上限 low；Turbo 关闭；目标范围外直接拒绝；审批超时 300s；循环重复 2 次直接失败；候选记忆 14 天过期；关闭自动经验抽取、按授权范围隔离召回、规划经验预算 200 tokens",
        ),
    ];
    let presets: Vec<Value> = defs
        .iter()
        .map(|(id, name, description)| {
            let map: serde_json::Map<String, Value> =
                preset_patch(id).unwrap_or_default().into_iter().collect();
            json!({
                "id": id,
                "name": name,
                "description": description,
                "settings": Value::Object(map),
            })
        })
        .collect();
    Json(json!({ "presets": presets, "keys": PRESET_KEYS }))
}

/// `POST /api/settings/presets/{id}/apply` 的请求体。
#[derive(Debug, Deserialize)]
pub struct ApplyPresetBody {
    #[serde(default)]
    pub dry_run: bool,
}

/// `POST /api/settings/presets/{id}/apply`：应用预设；`dry_run=true` 只返回 diff。
pub async fn apply_preset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<ApplyPresetBody>,
) -> Result<Json<Value>, HttpError> {
    let Some(patch) = preset_patch(&id) else {
        return Err(HttpError::new(
            ErrorCode::NotFound,
            format!("预设不存在: {id}"),
        ));
    };
    let current = settings_map(&state).await?;
    let changes: Vec<Value> = patch
        .iter()
        .filter_map(|(key, value)| {
            let old = current.get(key).cloned().unwrap_or(Value::Null);
            (old != *value).then(|| json!({ "key": key, "from": old, "to": value }))
        })
        .collect();
    if body.dry_run {
        return Ok(Json(json!({
            "preset": id,
            "dry_run": true,
            "changes": changes,
            "applied": false,
        })));
    }
    let obj: serde_json::Map<String, Value> = patch.iter().cloned().collect();
    let problems = validate_settings_patch(&obj);
    if !problems.is_empty() {
        return Err(validation(problems));
    }
    if id == "default" {
        let keys: Vec<String> = PRESET_KEYS.iter().map(|key| (*key).to_string()).collect();
        state
            .store
            .reset_settings(&keys)
            .await
            .map_err(HttpError::from)?;
    } else {
        state
            .store
            .set_settings(patch)
            .await
            .map_err(HttpError::from)?;
    }
    Ok(Json(json!({
        "preset": id,
        "dry_run": false,
        "changes": changes,
        "applied": true,
    })))
}

/// `GET /api/catalog/models`：内置模型目录（窗口/能力/价格），供设置页下拉选择。
pub async fn catalog_models(State(_state): State<Arc<AppState>>) -> Json<Value> {
    let models: Vec<Value> = wc_llm::catalog::entries()
        .iter()
        .map(|entry| {
            json!({
                "id": entry.id,
                "aliases": entry.aliases,
                "context_window": entry.context_window,
                "max_output": entry.max_output,
                "tools": entry.tools,
                "json_schema": entry.json_schema,
                "vision": entry.vision,
                "thinking": entry.thinking,
                "cache": entry.cache,
                "price": entry.price.map(|price| json!({
                    "input_per_million": price.input_per_million,
                    "output_per_million": price.output_per_million,
                    "cache_read_per_million": price.cache_read_per_million,
                    "cache_write_per_million": price.cache_write_per_million,
                })),
            })
        })
        .collect();
    Json(json!({
        "catalog_version": wc_llm::catalog::CATALOG_VERSION,
        "default_context_window": wc_llm::catalog::default_context_window(),
        "models": models,
    }))
}
