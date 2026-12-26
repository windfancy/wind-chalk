//! 由 `api.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// `GET /api/cli-tools?cwd=`：列出 CLI-tool 配置（全局 + 项目级；项目级未信任时 active=false）。
pub async fn list_cli_tools(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let cwd = prompts_cwd(query.get("cwd").map(String::as_str), None)?;
    let (entries, warnings) = crate::cli_tools::list(&state.paths, cwd.as_deref());
    Ok(Json(json!({ "tools": entries, "warnings": warnings })))
}

/// `POST /api/cli-tools` 的请求体。
#[derive(Debug, Deserialize)]
pub struct SaveCliToolBody {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub risk: Option<String>,
    #[serde(default)]
    pub params: Option<Value>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// 不传时沿用已有条目（新条目默认启用）。
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// `POST /api/cli-tools`：写入 cli-tools.json（全局或项目级）。
pub async fn save_cli_tool(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SaveCliToolBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let scope = body.scope.as_deref().unwrap_or("global");
    let cwd = prompts_cwd(body.cwd.as_deref(), None)?;
    let name = body.name.trim().to_string();
    let existing =
        crate::cli_tools::existing_spec(&state.paths, cwd.as_deref(), scope, &name);
    let spec = wc_tools::CliToolSpec {
        name,
        command: body.command.trim().to_string(),
        args: body.args,
        description: body.description,
        risk: body.risk,
        params: body.params,
        enabled: Some(body.enabled.unwrap_or_else(|| {
            existing.as_ref().map(|spec| spec.is_enabled()).unwrap_or(true)
        })),
    };
    let path =
        crate::cli_tools::save(&state.paths, cwd.as_deref(), scope, spec).map_err(|message| {
            validation(vec![FieldProblem::new(
                if message.contains("command") {
                    "command"
                } else {
                    "name"
                },
                message,
            )])
        })?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "saved": true, "path": path.to_string_lossy() })),
    ))
}

/// `DELETE /api/cli-tools/{name}?scope=&cwd=`
pub async fn delete_cli_tool(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let scope = query.get("scope").map(String::as_str).unwrap_or("global");
    let cwd = prompts_cwd(query.get("cwd").map(String::as_str), None)?;
    let removed = crate::cli_tools::delete(&state.paths, cwd.as_deref(), scope, &name)
        .map_err(|message| HttpError::new(ErrorCode::Validation, message))?;
    if !removed {
        return Err(HttpError::new(
            ErrorCode::NotFound,
            format!("CLI-tool 不存在: {name}"),
        ));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// `GET /api/mcp-servers?cwd=`：列出 MCP 配置（本批只展示，不启动 server）。
pub async fn list_mcp_servers(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let cwd = prompts_cwd(
        query.get("cwd").map(String::as_str),
        query.get("session_id").map(String::as_str),
    )?;
    let (entries, warnings) = crate::cli_tools::mcp_servers(&state.paths, cwd.as_deref());
    let probe = query
        .get("probe")
        .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes"));
    let mut servers: Vec<Value> = Vec::new();
    for entry in entries {
        let mut value = serde_json::to_value(&entry).unwrap_or_else(|_| json!({}));
        if probe && entry.active && entry.enabled {
            let config = wc_tools::McpServerConfig {
                name: entry.name.clone(),
                command: entry.command.clone(),
                args: entry.args.clone(),
                env: entry.env.clone(),
                url: entry.url.clone(),
                transport: Some(entry.transport.clone()),
                headers: entry.headers.clone(),
                risk: Some(entry.risk.clone()),
                enabled: Some(true),
            };
            match wc_tools::McpClient::connect(&config, wc_tools::mcp::DEFAULT_CONNECT_TIMEOUT)
                .await
            {
                Ok(client) => {
                    let names: Vec<String> = client
                        .tools()
                        .into_iter()
                        .map(|tool| wc_tools::tool_name_for(&entry.name, &tool.name))
                        .collect();
                    value["tools"] = json!(names);
                    value["probe_error"] = Value::Null;
                }
                Err(error) => {
                    value["tools"] = json!([]);
                    value["probe_error"] = json!(error);
                }
            }
        }
        servers.push(value);
    }
    Ok(Json(json!({
        "servers": servers,
        "warnings": warnings,
        "probed": probe,
        "started": false,
        "note": "列出配置不会连接 server；probe=true 会临时连接（stdio 进程 / 远程 HTTP·SSE）并列出工具名；运行时由 spawn_run 连接生效的 server 并注册 mcp__<server>__<tool>"
    })))
}

/// `GET /api/tools?cwd=`：内置工具 + 生效的 CLI-tool（含风险档）。
pub async fn list_tools(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let cwd = prompts_cwd(
        query.get("cwd").map(String::as_str),
        query.get("session_id").map(String::as_str),
    )?;
    let settings = settings_map(&state).await?;
    let ceiling = settings
        .get("tools.allow_risk")
        .and_then(|value| value.as_str())
        .and_then(RiskLevel::parse)
        .unwrap_or(RiskLevel::Medium);
    let registry = ToolRegistry::builtin_with_ceiling(ceiling);
    let disabled = parse_disabled_tools(
        settings
            .get("tools.disabled")
            .and_then(|value| value.as_str())
            .unwrap_or("[]"),
    );
    let policies = wc_tools::parse_tool_policies_strict(
        settings
            .get("tools.policies")
            .and_then(|value| value.as_str())
            .unwrap_or("{}"),
    )
    .unwrap_or_default();
    let approval_of = |name: &str| {
        policies
            .get(name)
            .map(|policy| policy.approval.as_str().to_string())
            .unwrap_or_else(|| "inherit".to_string())
    };
    let policy_risk_of = |name: &str| {
        policies
            .get(name)
            .and_then(|policy| policy.risk)
            .map(|risk| risk.as_str().to_string())
    };
    let builtin: Vec<Value> = registry
        .all_spec_tuples()
        .into_iter()
        .map(|(name, description, _)| {
            let declared = registry.risk_of(&name);
            let effective = policy_risk_of(&name)
                .as_deref()
                .and_then(RiskLevel::parse)
                .or(declared);
            json!({
                "name": name,
                "description": description,
                "risk": declared.map(|risk| risk.as_str()),
                "effective_risk": effective.map(|risk| risk.as_str()),
                "approval": approval_of(&name),
                "policy_risk": policy_risk_of(&name),
                "enabled": !disabled.contains(&name),
            })
        })
        .collect();
    let (mut cli, mut warnings) = crate::cli_tools::list(&state.paths, cwd.as_deref());
    for entry in &mut cli {
        entry.enabled = entry.enabled && entry.active && !disabled.contains(&entry.name);
    }
    let cli: Vec<Value> = cli
        .into_iter()
        .map(|entry| {
            let mut value = serde_json::to_value(&entry).unwrap_or_else(|_| json!({}));
            value["approval"] = json!(approval_of(&entry.name));
            value["policy_risk"] = json!(policy_risk_of(&entry.name));
            value["effective_risk"] =
                json!(policy_risk_of(&entry.name).unwrap_or(entry.risk.clone()));
            value
        })
        .collect();
    let (custom, custom_warnings) = crate::custom_tools::list(&state.paths, cwd.as_deref());
    warnings.extend(custom_warnings);
    let custom: Vec<Value> = custom
        .into_iter()
        .map(|entry| {
            let mut value = serde_json::to_value(&entry).unwrap_or_else(|_| json!({}));
            value["approval"] = json!(approval_of(&entry.name));
            value["policy_risk"] = json!(policy_risk_of(&entry.name));
            value["effective_risk"] =
                json!(policy_risk_of(&entry.name).unwrap_or(entry.risk.clone()));
            value["registered"] = json!(
                entry.active
                    && entry.enabled
                    && entry.script_missing != Some(true)
                    && !disabled.contains(&entry.name)
            );
            value
        })
        .collect();
    Ok(Json(json!({
        "builtin": builtin,
        "cli_tools": cli,
        "custom_tools": custom,
        "disabled": disabled,
        "policies": policies,
        "warnings": warnings,
        "allow_risk": ceiling.as_str(),
    })))
}

/// `PATCH /api/tools/{name}` 的请求体（字段都可选：只改传了的）。
#[derive(Debug, Deserialize)]
pub struct PatchToolBody {
    /// 启用/禁用（写入 `tools.disabled`）。
    #[serde(default)]
    pub enabled: Option<bool>,
    /// 审批等级：`inherit` / `require` / `allow`（写入 `tools.policies`）。
    #[serde(default)]
    pub approval: Option<String>,
    /// 风险档覆盖：`low|medium|high|critical`；`null` 清除覆盖。
    #[serde(default, deserialize_with = "optional_nullable")]
    pub risk: Option<Option<String>>,
}

/// `PATCH /api/tools/{name}`：工具卡片的开关 / 审批等级 / 风险档覆盖。
pub async fn patch_tool(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(body): Json<PatchToolBody>,
) -> Result<Json<Value>, HttpError> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "name",
            "工具名不能为空",
        )]));
    }
    let settings = settings_map(&state).await?;
    let mut disabled = parse_disabled_tools(
        settings
            .get("tools.disabled")
            .and_then(|value| value.as_str())
            .unwrap_or("[]"),
    );
    let mut policies = wc_tools::parse_tool_policies_strict(
        settings
            .get("tools.policies")
            .and_then(|value| value.as_str())
            .unwrap_or("{}"),
    )
    .unwrap_or_default();
    let mut patch: Vec<(String, Value)> = Vec::new();
    if let Some(enabled) = body.enabled {
        if enabled {
            disabled.retain(|item| item != &name);
        } else if !disabled.contains(&name) {
            disabled.push(name.clone());
        }
        let text = serde_json::to_string(&disabled).unwrap_or_else(|_| "[]".to_string());
        patch.push(("tools.disabled".to_string(), json!(text)));
    }
    let mut policy_changed = false;
    let mut policy = policies.get(&name).copied().unwrap_or_default();
    if let Some(approval_text) = body.approval.as_deref() {
        let Some(mode) = wc_tools::ApprovalMode::parse(approval_text) else {
            return Err(validation(vec![FieldProblem::new(
                "approval",
                "approval 只能是 inherit / require / allow",
            )]));
        };
        policy.approval = mode;
        policy_changed = true;
    }
    if let Some(risk_value) = &body.risk {
        match risk_value {
            None => policy.risk = None,
            Some(text) => {
                let Some(risk) = RiskLevel::parse(text) else {
                    return Err(validation(vec![FieldProblem::new(
                        "risk",
                        "risk 只能是 low / medium / high / critical 或 null",
                    )]));
                };
                policy.risk = Some(risk);
            }
        }
        policy_changed = true;
    }
    if policy_changed {
        if policy.approval == wc_tools::ApprovalMode::Inherit && policy.risk.is_none() {
            policies.remove(&name);
        } else {
            policies.insert(name.clone(), policy);
        }
        let text = serde_json::to_string(&policies).unwrap_or_else(|_| "{}".to_string());
        patch.push(("tools.policies".to_string(), json!(text)));
    }
    if !patch.is_empty() {
        state
            .store
            .set_settings(patch)
            .await
            .map_err(HttpError::from)?;
    }
    Ok(Json(json!({
        "name": name,
        "enabled": !disabled.contains(&name),
        "disabled": disabled,
        "approval": policies
            .get(&name)
            .map(|policy| policy.approval.as_str().to_string())
            .unwrap_or_else(|| "inherit".to_string()),
        "policy_risk": policies
            .get(&name)
            .and_then(|policy| policy.risk)
            .map(|risk| risk.as_str().to_string()),
    })))
}

/// `GET /api/fs/list?path=`：列出本地目录（供「选择工具路径」弹窗用；不传 `path` 时列主目录）。
pub async fn list_fs(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let raw = query
        .get("path")
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty());
    let requested = match raw {
        Some(text) => PathBuf::from(text),
        None => state.paths.home.clone(),
    };
    let dir = std::fs::canonicalize(&requested).map_err(|_| {
        validation(vec![FieldProblem::new(
            "path",
            format!("目录不存在: {}", requested.display()),
        )])
    })?;
    if !dir.is_dir() {
        return Err(validation(vec![FieldProblem::new("path", "不是目录")]));
    }
    let mut entries: Vec<Value> = Vec::new();
    if let Ok(read) = std::fs::read_dir(&dir) {
        for entry in read.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let is_dir = meta.is_dir();
            let executable = !is_dir && is_executable_file(&path);
            entries.push(json!({
                "name": name,
                "path": path.to_string_lossy(),
                "is_dir": is_dir,
                "executable": executable,
                "size": if is_dir { 0 } else { meta.len() },
            }));
        }
    }
    entries.sort_by(|a, b| {
        let a_dir = a["is_dir"].as_bool().unwrap_or(false);
        let b_dir = b["is_dir"].as_bool().unwrap_or(false);
        b_dir.cmp(&a_dir).then_with(|| {
            a["name"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&b["name"].as_str().unwrap_or("").to_lowercase())
        })
    });
    Ok(Json(json!({
        "path": dir.to_string_lossy(),
        "parent": dir.parent().map(|parent| parent.to_string_lossy().to_string()),
        "entries": entries,
    })))
}

#[cfg(windows)]
fn is_executable_file(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "exe" | "bat" | "cmd" | "com" | "ps1"
            )
        })
        .unwrap_or(false)
}

#[cfg(unix)]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// `POST /api/cli-tools/probe` 的请求体。
#[derive(Debug, Deserialize)]
pub struct ProbeCliBody {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

/// `POST /api/cli-tools/probe`：跑 `<command> --help`/`-h`（含子命令与“输出后挂起”进程处理），
/// 自动生成名字 / 描述 / 参数模板（`{{参数}}`）/ 参数 schema / 风险档建议 / 子命令列表。
pub async fn probe_cli_tool(Json(body): Json<ProbeCliBody>) -> Result<Json<Value>, HttpError> {
    let command = body.command.trim().to_string();
    if command.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "command",
            "command 不能为空",
        )]));
    }
    crate::cli_probe::probe(&command, &body.args)
        .await
        .map(Json)
        .map_err(|message| validation(vec![FieldProblem::new("command", message)]))
}

// ---------------------------------------------------------------- 系统原生路径对话框 / 数据库路径迁移

/// `POST /api/fs/pick` 的请求体。
#[derive(Debug, Deserialize)]
pub struct PickPathBody {
    /// `dir` / `file` / `save`。
    pub kind: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub default_name: Option<String>,
}

/// `POST /api/fs/pick`：在服务端所在机器上弹出系统原生对话框，返回选中的路径（取消返回 `cancelled: true`）。
pub async fn pick_path(Json(body): Json<PickPathBody>) -> Result<Json<Value>, HttpError> {
    let Some(kind) = crate::pick::PickKind::parse(&body.kind) else {
        return Err(validation(vec![FieldProblem::new(
            "kind",
            "kind 只能是 dir / file / save",
        )]));
    };
    match crate::pick::pick_with_os_dialog(
        kind,
        body.title.as_deref(),
        body.default_name.as_deref(),
    )
    .await
    {
        Ok(Some(path)) => Ok(Json(json!({ "path": path, "cancelled": false }))),
        Ok(None) => Ok(Json(json!({ "path": null, "cancelled": true }))),
        Err(message) => Err(HttpError(ApiError::new(ErrorCode::Validation, message))),
    }
}
