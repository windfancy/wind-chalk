//! 由 `api.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// `GET /api/sessions/{id}/board`：任务白板 + 关键情报 + 多智能体监测（活跃运行 / 角色绑定 / 已启用工具列表）。
pub async fn get_board(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    let tasks = state
        .store
        .list_board_tasks(&session.id)
        .await
        .map_err(HttpError::from)?;
    let findings = state
        .store
        .list_board_findings(&session.id)
        .await
        .map_err(HttpError::from)?;
    let reviews = state
        .store
        .list_finding_reviews(&session.id)
        .await
        .map_err(HttpError::from)?;
    let findings_json: Vec<Value> = findings
        .iter()
        .map(|finding| {
            reviews
                .iter()
                .find(|review| review.finding_id == finding.id)
                .map(|review| finding_with_review(finding, review))
                .unwrap_or_else(|| serde_json::to_value(finding).unwrap_or_default())
        })
        .collect();
    let run = match session.active_run_id.as_deref() {
        Some(run_id) => state.store.get_run(run_id).await.ok().flatten().map(|row| {
            json!({
                "id": row.id,
                "status": row.status,
                "goal": row.goal,
                "error": row.error,
                "started_at": row.started_at,
                "spent_tokens": row.spent_tokens,
                "spent_turns": row.spent_turns,
            })
        }),
        None => None,
    };

    // 已启用工具列表（执行器可见的内置 + CLI 工具；已剔除被禁用项）
    let settings = settings_map(&state).await?;
    let ceiling = settings
        .get("tools.allow_risk")
        .and_then(|value| value.as_str())
        .and_then(RiskLevel::parse)
        .unwrap_or(RiskLevel::Medium);
    let disabled = parse_disabled_tools(
        settings
            .get("tools.disabled")
            .and_then(|value| value.as_str())
            .unwrap_or("[]"),
    );
    let registry = ToolRegistry::builtin_with_ceiling(ceiling);
    let mut tools: Vec<Value> = registry
        .spec_tuples()
        .into_iter()
        .filter(|(name, _, _)| !disabled.contains(name))
        .map(|(name, description, _)| {
            json!({
                "name": name,
                "description": description,
                "source": "builtin",
                "risk": registry.risk_of(&name).map(|risk| risk.as_str()),
            })
        })
        .collect();
    let cwd = session.cwd.clone();
    let (cli_tools, _) =
        crate::cli_tools::list(&state.paths, cwd.as_deref().map(std::path::Path::new));
    for entry in cli_tools {
        if entry.active && entry.enabled && !disabled.contains(&entry.name) {
            tools.push(json!({
                "name": entry.name,
                "description": entry.description,
                "source": "cli",
                "risk": entry.risk,
                "command": entry.command,
                "args": entry.args,
                "params": entry.params,
            }));
        }
    }
    let (custom_tools, _) =
        crate::custom_tools::list(&state.paths, cwd.as_deref().map(std::path::Path::new));
    for entry in custom_tools {
        if entry.active
            && entry.enabled
            && entry.script_missing != Some(true)
            && !disabled.contains(&entry.name)
        {
            tools.push(json!({
                "name": entry.name,
                "description": entry.description,
                "source": if entry.kind == "http" { "http" } else { "script" },
                "risk": entry.risk,
                "method": entry.method,
                "url": entry.url,
                "headers": entry.headers,
                "body": entry.body,
                "runtime": entry.runtime,
                "file": entry.file,
                "params": entry.params,
            }));
        }
    }

    // 多智能体监测：每个角色的绑定链 + 任务分配/进行中/待验收统计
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
    let available: Vec<String> = profiles
        .iter()
        .filter(|profile| profile.enabled)
        .map(|profile| profile.name.clone())
        .collect();
    let mut agents = Vec::new();
    for role in Role::ALL {
        let role = *role;
        let chain = wc_core::roles::resolve_chain(role, &bindings, active.as_deref(), &available);
        let role_name = role.as_str();
        let assigned: Vec<&wc_store::BoardTask> = tasks
            .iter()
            .filter(|task| task.owner.as_deref() == Some(role_name))
            .collect();
        let in_progress: Vec<&wc_store::BoardTask> = assigned
            .iter()
            .copied()
            .filter(|task| task.status == "in_progress" || task.status == "dispatched")
            .collect();
        let review: Vec<&wc_store::BoardTask> = assigned
            .iter()
            .copied()
            .filter(|task| task.status == "review")
            .collect();
        let done = assigned.iter().filter(|task| task.status == "done").count();
        let failed = assigned
            .iter()
            .filter(|task| task.status == "failed" || task.status == "rejected")
            .count();
        let current_task = in_progress
            .first()
            .or_else(|| review.first())
            .map(|task| json!({"id": task.id, "title": task.title, "status": task.status}));
        let status = if run.is_some()
            && (role == Role::Planner
                || (role == Role::Executor && !in_progress.is_empty())
                || (role == Role::Judge && !review.is_empty()))
        {
            "active"
        } else if current_task.is_some() {
            "assigned"
        } else {
            "idle"
        };
        agents.push(json!({
            "role": role_name,
            "chain": chain.targets.iter().map(|target| target.profile.clone()).collect::<Vec<_>>(),
            "missing": chain.missing,
            "bound": !chain.targets.is_empty(),
            "status": status,
            "tasks": {
                "assigned": assigned.len(),
                "in_progress": in_progress.len(),
                "review": review.len(),
                "done": done,
                "failed": failed,
            },
            "current_task": current_task,
            "tools": tools.iter().map(|tool| tool["name"].clone()).collect::<Vec<_>>(),
        }));
    }

    let mut stats = serde_json::Map::new();
    for status in wc_agent::TASK_STATUSES {
        let count = tasks.iter().filter(|task| task.status == *status).count();
        stats.insert((*status).to_string(), json!(count));
    }
    stats.insert("total".to_string(), json!(tasks.len()));

    Ok(Json(json!({
        "session": {
            "id": session.id,
            "title": session.title,
            "cwd": session.cwd,
            "status": session.status,
        },
        "run": run,
        "tasks": tasks,
        "findings": findings_json,
        "subagents": state
            .store
            .list_subagents(&session.id)
            .await
            .map_err(HttpError::from)?,
        "agents": agents,
        "tools": tools,
        "stats": stats,
    })))
}

/// `POST /api/sessions/{id}/tasks`：人工向任务白板添加任务（待下发）。
#[derive(Debug, Deserialize)]
pub struct CreateTaskBody {
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub acceptance: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub priority: Option<i64>,
}

pub async fn create_board_task(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<CreateTaskBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    let title = body.title.trim();
    if title.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "title",
            "任务标题不能为空",
        )]));
    }
    let task = state
        .store
        .create_board_task(wc_store::NewBoardTask {
            session_id: session.id,
            run_id: session.active_run_id.clone(),
            plan_node_key: None,
            title: title.to_string(),
            description: body
                .description
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty()),
            acceptance: body
                .acceptance
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty()),
            status: Some("pending".to_string()),
            owner: body
                .owner
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty()),
            priority: body.priority.unwrap_or(0),
            created_by: Some("user".to_string()),
        })
        .await
        .map_err(HttpError::from)?;
    Ok((StatusCode::CREATED, Json(json!({ "task": task }))))
}

/// `PATCH /api/tasks/{id}`：任务下发 / 状态更新 / 验收（done / rejected）/ 驳回说明。
#[derive(Debug, Deserialize)]
pub struct UpdateTaskBody {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub acceptance: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default)]
    pub result_summary: Option<String>,
    #[serde(default)]
    pub review_note: Option<String>,
}

pub async fn update_board_task(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<UpdateTaskBody>,
) -> Result<Json<Value>, HttpError> {
    if let Some(status) = body.status.as_deref()
        && !wc_agent::TASK_STATUSES.contains(&status)
    {
        return Err(validation(vec![FieldProblem::new(
            "status",
            "status 只能是 pending / dispatched / in_progress / review / done / rejected / failed",
        )]));
    }
    let current = state
        .store
        .get_board_task(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("任务不存在: {id}"),
            ))
        })?;
    // 验收约束：置为 done（验收通过）或 rejected（驳回）需要任务处于 review（或进行中）
    if let Some(status) = body.status.as_deref()
        && matches!(status, "done" | "rejected")
        && !matches!(
            current.status.as_str(),
            "review" | "in_progress" | "dispatched"
        )
    {
        return Err(validation(vec![FieldProblem::new(
            "status",
            format!(
                "当前任务状态为 {}，需先生成/提交验收后再验收或驳回",
                current.status
            ),
        )]));
    }
    let updated = state
        .store
        .update_board_task(
            &id,
            wc_store::BoardTaskPatch {
                title: body
                    .title
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty()),
                description: body.description,
                acceptance: body.acceptance,
                status: body.status.map(|text| text.trim().to_string()),
                owner: body.owner,
                priority: body.priority,
                result_summary: body.result_summary,
                review_note: body.review_note,
                position: None,
            },
        )
        .await
        .map_err(HttpError::from)?;
    let Some(task) = updated else {
        return Err(HttpError(ApiError::new(
            ErrorCode::NotFound,
            format!("任务不存在: {id}"),
        )));
    };
    Ok(Json(json!({ "task": task })))
}

/// `DELETE /api/tasks/{id}`：删除白板任务。
pub async fn delete_board_task(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let deleted = state
        .store
        .delete_board_task(&id)
        .await
        .map_err(HttpError::from)?;
    if !deleted {
        return Err(HttpError(ApiError::new(
            ErrorCode::NotFound,
            format!("任务不存在: {id}"),
        )));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// `POST /api/sessions/{id}/findings`：人工向关键情报共享板添加一条情报。
#[derive(Debug, Deserialize)]
pub struct CreateFindingBody {
    #[serde(default)]
    pub kind: Option<String>,
    pub content: String,
    #[serde(default)]
    pub task_id: Option<String>,
}

pub async fn create_board_finding(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<CreateFindingBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    let content = body.content.trim();
    if content.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "content",
            "情报内容不能为空",
        )]));
    }
    let finding = state
        .store
        .add_board_finding(wc_store::NewBoardFinding {
            session_id: session.id,
            run_id: session.active_run_id.clone(),
            task_id: body.task_id,
            kind: body.kind,
            content: content.to_string(),
            source: Some("user".to_string()),
        })
        .await
        .map_err(HttpError::from)?;
    Ok((StatusCode::CREATED, Json(json!({ "finding": finding }))))
}
