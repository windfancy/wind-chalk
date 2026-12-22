//! 由 `api.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// `GET /api/sessions?limit=`
pub async fn list_sessions(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(50);
    let sessions = state
        .store
        .list_sessions(limit)
        .await
        .map_err(HttpError::from)?;
    let views: Vec<Value> = sessions
        .into_iter()
        .map(|session| session_view(&state, session))
        .collect();
    Ok(Json(json!({ "sessions": views })))
}

/// `POST /api/sessions`
pub async fn create_session(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateSessionBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let id = wc_core::ids::new_id("s");
    let title = body
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let cwd = match body.cwd.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        Some(cwd) => Some(cwd.to_string()),
        None => {
            // `workspace.default_cwd`：新建会话未指定 cwd 时的默认工作目录（无效则报 400，不默默忽略）
            let settings = settings_map(&state).await?;
            let default_cwd = settings
                .get("workspace.default_cwd")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|cwd| !cwd.is_empty())
                .map(str::to_string);
            if let Some(default_cwd) = &default_cwd
                && !std::path::Path::new(default_cwd).is_dir()
            {
                return Err(validation(vec![FieldProblem::new(
                    "cwd",
                    format!("默认工作目录（workspace.default_cwd）不存在: {default_cwd}"),
                )]));
            }
            default_cwd
        }
    };
    if let Some(cwd) = cwd.as_deref()
        && !std::path::Path::new(cwd).is_dir()
    {
        return Err(validation(vec![FieldProblem::new(
            "cwd",
            format!("工作目录不存在: {cwd}"),
        )]));
    }
    state
        .store
        .create_session(&id, title, cwd.as_deref())
        .await
        .map_err(HttpError::from)?;
    let session = state
        .store
        .get_session(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| session_not_found(&id))?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "session": session_view(&state, session) })),
    ))
}

/// `GET /api/sessions/{id}`
pub async fn get_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let session = state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| session_not_found(&session_id))?;
    let mut view = session_view(&state, session);
    // 会话级用量与预算（聊天页预算条用，§5.3）
    let spent = state
        .store
        .session_spent_tokens(&session_id)
        .await
        .unwrap_or(0)
        .max(0) as u64;
    let budget_tokens = settings_map(&state)
        .await
        .ok()
        .map(|settings| {
            settings::int_or(settings.get("limits.budget_tokens"), "limits.budget_tokens").max(0)
                as u64
        })
        .unwrap_or(0);
    view["spent_tokens"] = json!(spent);
    view["budget_tokens"] = json!(budget_tokens);
    Ok(Json(json!({ "session": view })))
}

/// `PATCH /api/sessions/{id}`
pub async fn rename_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<RenameSessionBody>,
) -> Result<Json<Value>, HttpError> {
    let title = match body.title.as_deref().map(str::trim) {
        Some("") => {
            return Err(validation(vec![FieldProblem::new("title", "标题不能为空")]));
        }
        Some(title) => Some(title.to_string()),
        None => None,
    };
    let cwd_change = body.cwd.as_deref().map(str::trim).map(str::to_string);
    if let Some(cwd) = cwd_change.as_deref().filter(|cwd| !cwd.is_empty())
        && !std::path::Path::new(cwd).is_dir()
    {
        return Err(validation(vec![FieldProblem::new(
            "cwd",
            format!("工作目录不存在: {cwd}"),
        )]));
    }
    if title.is_none() && cwd_change.is_none() {
        return Err(validation(vec![FieldProblem::new(
            "title",
            "至少提供 title 或 cwd",
        )]));
    }
    if let Some(title) = title.as_deref() {
        let updated = state
            .store
            .rename_session(&session_id, title)
            .await
            .map_err(HttpError::from)?;
        if !updated {
            return Err(session_not_found(&session_id));
        }
    }
    if let Some(cwd) = cwd_change.as_deref() {
        let cwd_value = (!cwd.is_empty()).then_some(cwd);
        let updated = state
            .store
            .update_session_cwd(&session_id, cwd_value)
            .await
            .map_err(HttpError::from)?;
        if !updated {
            return Err(session_not_found(&session_id));
        }
    }
    let session = state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| session_not_found(&session_id))?;
    Ok(Json(json!({ "session": session_view(&state, session) })))
}

/// `DELETE /api/sessions/{id}`
pub async fn delete_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    if state.runs.cancel(&session_id) {
        tracing::info!(%session_id, "删除会话前取消活动运行");
    }
    let deleted = state
        .store
        .delete_session(&session_id)
        .await
        .map_err(HttpError::from)?;
    if !deleted {
        return Err(session_not_found(&session_id));
    }
    state.runs.finish(&session_id);
    drop_gate(&state, &session_id);
    state.questions.cancel_for_session(&session_id);
    let _ = state.store.cancel_pending_questions(&session_id).await;
    Ok(Json(json!({ "deleted": true })))
}

// ---------------------------------------------------------------- 消息与运行

/// `GET /api/sessions/{id}/messages?limit=`
pub async fn session_messages(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    if state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .is_none()
    {
        return Err(session_not_found(&session_id));
    }
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(100);
    let rows = state
        .store
        .history(&session_id, limit)
        .await
        .map_err(HttpError::from)?;
    let messages: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let content = MessageContent::from_json(&row.content_json);
            json!({
                "id": row.id,
                "channel_seq": row.channel_seq,
                "run_id": row.run_id,
                "role": row.role,
                "content": content,
                "provider": row.provider,
                "model": row.model,
                "agent_role": row.agent_role,
                "created_at": row.created_at,
            })
        })
        .collect();
    Ok(Json(json!({ "messages": messages })))
}

/// `POST /api/sessions/{id}/messages`：发消息并启动运行。
pub async fn post_message(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<PostMessageBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let content = body.content.trim().to_string();
    // 纯附件消息（content 为空但有 attachments）是合法的；两边都空才拒。
    if content.is_empty() && body.attachments.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "content",
            "消息内容不能为空（没有附件时必须写正文）",
        )]));
    }
    let session = state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| session_not_found(&session_id))?;

    if state.runs.is_running(&session_id) || session.active_run_id.is_some() {
        return Err(HttpError(ApiError::new(
            ErrorCode::ActiveRun,
            "该会话已有活动运行：等它结束，或用 /steer 插话、/cancel 取消",
        )));
    }

    // 先把运行时（含 Provider）组装好：配置问题应该在发消息时就报错，而不是进运行后才失败。
    let runtime = load_runtime(&state, Some(&session_id)).await?;
    let provider = executor_provider_for(&state, &runtime).await?;
    let settings = settings_map(&state).await?;
    let prior_spent = state
        .store
        .session_spent_tokens(&session_id)
        .await
        .unwrap_or(0)
        .max(0) as u64;
    let workdir = workdir_for(&session)?;

    // 附件（§5.7）：图片在无多模态输入路径时替为占位文本；文本类截断后嵌入正文。
    let mut content = content;
    let mut attached_rows = Vec::new();
    let mut placeholders = 0usize;
    for attachment_id in &body.attachments {
        let row = state
            .store
            .get_attachment(attachment_id)
            .await
            .map_err(HttpError::from)?
            .filter(|row| row.session_id == session_id)
            .ok_or_else(|| {
                validation(vec![FieldProblem::new(
                    "attachments",
                    format!("附件不存在或不属于本会话: {attachment_id}"),
                )])
            })?;
        if row.mime.starts_with("image/") {
            content.push_str(&format!("\n[image: {}, {} bytes]", row.name, row.bytes));
            placeholders += 1;
        } else {
            let bytes = std::fs::read(state.paths.files_dir.join(&row.sha256)).unwrap_or_default();
            let text: String = String::from_utf8_lossy(&bytes).chars().take(4000).collect();
            content.push_str(&format!(
                "\n[附件: {}（{}，{} bytes）]\n{}\n[/附件: {}]",
                row.name, row.mime, row.bytes, text, row.name
            ));
        }
        attached_rows.push(row);
    }
    if placeholders > 0 {
        let _ = state
            .writer
            .publish_ack(wc_store::chat::notice(
                &session_id,
                "attachment.placeholder",
                &format!("{placeholders} 个图片附件已替换为占位文本（[image: 名称, 字节数]）"),
                "info",
            ))
            .await;
    }
    // 附件写入证据库（`evidence.kind = attachment`，§5.7）：附件可被证据引用/导出。
    for row in &attached_rows {
        let Ok(bytes) = std::fs::read(state.paths.files_dir.join(&row.sha256)) else {
            continue;
        };
        if let Err(error) = state
            .store
            .write_evidence(
                &state.paths.evidence_dir,
                wc_store::NewEvidence {
                    session_id: session_id.clone(),
                    run_id: None,
                    tool_call_id: None,
                    kind: "attachment".to_string(),
                    bytes,
                    mime: Some(row.mime.clone()),
                    meta_json: Some(
                        json!({ "attachment_id": row.id, "name": row.name, "sha256": row.sha256 })
                            .to_string(),
                    ),
                },
            )
            .await
        {
            tracing::warn!(%error, attachment = %row.id, "附件证据落盘失败");
        }
    }

    let message = state
        .store
        .append_message(
            &session_id,
            None,
            "user",
            &MessageContent::text(&content).to_json(),
            None,
            None,
            None,
        )
        .await
        .map_err(HttpError::from)?;

    for row in &attached_rows {
        let _ = state
            .store
            .attach_attachment_to_message(&row.id, message.id)
            .await;
    }

    let Some(run) = state
        .store
        .create_run(&session_id, &content)
        .await
        .map_err(HttpError::from)?
    else {
        return Err(HttpError(ApiError::new(
            ErrorCode::ActiveRun,
            "该会话已有活动运行",
        )));
    };

    spawn_run(
        &state,
        &session_id,
        &run.id,
        workdir,
        provider,
        runtime,
        settings,
        None,
        prior_spent,
        state
            .store
            .get_session_target_scope(&session_id)
            .await
            .unwrap_or(None),
        None,
    );

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "run_id": run.id,
            "message_id": message.id,
            "channel_seq": message.channel_seq,
        })),
    ))
}

/// `POST /api/sessions/{id}/cancel`
pub async fn cancel_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    if state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .is_none()
    {
        return Err(session_not_found(&session_id));
    }
    let cancelled = state.runs.cancel(&session_id);
    state.questions.cancel_for_session(&session_id);
    let _ = state.store.cancel_pending_questions(&session_id).await;
    Ok(Json(json!({ "cancelled": cancelled })))
}

/// `POST /api/sessions/{id}/steer`
pub async fn steer_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<QueueInputBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    queue_input(&state, &session_id, "steer", &body.content).await
}

/// `POST /api/sessions/{id}/followup`
pub async fn followup_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<QueueInputBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    queue_input(&state, &session_id, "followup", &body.content).await
}

async fn queue_input(
    state: &Arc<AppState>,
    session_id: &str,
    kind: &str,
    content: &str,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let content = content.trim();
    if content.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "content",
            "内容不能为空",
        )]));
    }
    let session = state
        .store
        .get_session(session_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| session_not_found(session_id))?;
    if !state.runs.is_running(session_id) && session.active_run_id.is_none() {
        return Err(HttpError(ApiError::new(
            ErrorCode::Conflict,
            format!("该会话没有活动运行，{kind} 无意义：直接 POST /messages"),
        )));
    }
    let id = state
        .store
        .enqueue_input(
            session_id,
            session.active_run_id.as_deref(),
            kind,
            &MessageContent::text(content).to_json(),
        )
        .await
        .map_err(HttpError::from)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "queued_id": id, "kind": kind })),
    ))
}

/// `POST /api/sessions/{id}/resume`：为被中断的会话再开一个运行（M1 简化版）。
pub async fn resume_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<ResumeBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let session = state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| session_not_found(&session_id))?;
    if state.runs.is_running(&session_id) || session.active_run_id.is_some() {
        return Err(HttpError(ApiError::new(
            ErrorCode::ActiveRun,
            "该会话已有活动运行，无需恢复",
        )));
    }
    let runtime = load_runtime(&state, Some(&session_id)).await?;
    let settings = settings_map(&state).await?;
    let provider = executor_provider_for(&state, &runtime).await?;
    let workdir = workdir_for(&session)?;

    // 从最近一次检查点里取计划 id：已完成节点不重放（M3）。
    let resume_plan_id = state
        .store
        .latest_checkpoint(&session_id)
        .await
        .ok()
        .flatten()
        .and_then(|checkpoint| {
            serde_json::from_str::<serde_json::Value>(&checkpoint)
                .ok()
                .and_then(|value| value.get("plan_id")?.as_str().map(str::to_string))
        });
    let prior_spent = state
        .store
        .session_spent_tokens(&session_id)
        .await
        .unwrap_or(0)
        .max(0) as u64;

    let goal = body
        .goal
        .as_deref()
        .map(str::trim)
        .filter(|goal| !goal.is_empty())
        .unwrap_or("继续上一次被中断的任务")
        .to_string();

    let message = state
        .store
        .append_message(
            &session_id,
            None,
            "user",
            &MessageContent::text(&goal).to_json(),
            None,
            None,
            None,
        )
        .await
        .map_err(HttpError::from)?;
    let Some(run) = state
        .store
        .create_run(&session_id, &goal)
        .await
        .map_err(HttpError::from)?
    else {
        return Err(HttpError(ApiError::new(
            ErrorCode::ActiveRun,
            "该会话已有活动运行",
        )));
    };
    spawn_run(
        &state,
        &session_id,
        &run.id,
        workdir,
        provider,
        runtime,
        settings,
        resume_plan_id,
        prior_spent,
        state
            .store
            .get_session_target_scope(&session_id)
            .await
            .unwrap_or(None),
        None,
    );
    Ok((
        StatusCode::CREATED,
        Json(json!({ "run_id": run.id, "message_id": message.id })),
    ))
}

/// `GET /api/runs/{id}`
pub async fn get_run(
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let run = state
        .store
        .get_run(&run_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("运行不存在: {run_id}"),
            ))
        })?;
    let tool_calls = state
        .store
        .tool_calls_for_run(&run_id)
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({ "run": run, "tool_calls": tool_calls })))
}

// ---------------------------------------------------------------- 通道查询

/// `GET /api/sessions/{id}/channel?channel=&kind=&task_id=&corr_id=&after=&limit=`
pub async fn session_channel(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    if state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .is_none()
    {
        return Err(session_not_found(&session_id));
    }
    let after = query
        .get("after")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(50)
        .min(500);

    let channel = match query.get("channel").map(String::as_str) {
        None | Some("") => None,
        Some(text) => Some(Channel::parse(text).ok_or_else(|| {
            validation(vec![FieldProblem::new(
                "channel",
                format!("channel 只支持 plan/execution/eval/context/system，得到 {text}"),
            )])
        })?),
    };
    let filter = ChannelFilter {
        channel,
        kind: query.get("kind").cloned().filter(|value| !value.is_empty()),
        task_id: query
            .get("task_id")
            .cloned()
            .filter(|value| !value.is_empty()),
        corr_id: query
            .get("corr_id")
            .cloned()
            .filter(|value| !value.is_empty()),
    };

    let messages = state
        .store
        .read_after(&session_id, after, &filter, limit)
        .await
        .map_err(|error| HttpError(ApiError::new(ErrorCode::Internal, error.to_string())))?;
    let next_after = messages.last().map(|message| message.seq).unwrap_or(after);
    Ok(Json(json!({
        "messages": messages,
        "count": messages.len(),
        "next_after": next_after,
    })))
}

// ---------------------------------------------------------------- 模型 Profile

async fn session_scope_view(state: &Arc<AppState>, session_id: &str) -> Result<Value, HttpError> {
    let session = resolve_session(state, session_id).await?;
    let settings = settings_map(state).await?;
    let override_text = state
        .store
        .get_session_target_scope(&session.id)
        .await
        .map_err(HttpError::from)?;
    let global_text = settings
        .get("tools.target_scope")
        .and_then(|value| value.as_str())
        .unwrap_or("[]");
    let global_targets: Vec<String> = serde_json::from_str(global_text).unwrap_or_default();
    let override_targets: Option<Vec<String>> = override_text
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok());
    let effective_targets = override_targets
        .clone()
        .unwrap_or_else(|| global_targets.clone());
    let mode = settings
        .get("tools.target_scope_mode")
        .and_then(|value| value.as_str())
        .unwrap_or("approval");
    Ok(json!({
        "session_id": session.id,
        "targets": override_targets,
        "inherited": override_targets.is_none(),
        "global_targets": global_targets,
        "effective_targets": effective_targets,
        "mode": mode,
    }))
}

/// `GET /api/sessions/{id}/scope`：会话目标范围（覆盖 / 继承全局）。
pub async fn get_session_scope(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    Ok(Json(session_scope_view(&state, &session_id).await?))
}

/// `PUT /api/sessions/{id}/scope`：设置会话级目标范围覆盖（数组；空数组 = 显式不限制）。
pub async fn put_session_scope(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    let entries: Vec<String> =
        serde_json::from_value::<Vec<String>>(body.get("targets").cloned().unwrap_or(json!([])))
            .map_err(|error| {
                validation(vec![FieldProblem::new(
                    "targets",
                    format!("targets 必须是字符串数组：{error}"),
                )])
            })?;
    if let Err(message) = wc_tools::TargetScope::parse_entries(&entries) {
        return Err(validation(vec![FieldProblem::new("targets", message)]));
    }
    let text = serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string());
    state
        .store
        .set_session_target_scope(&session.id, Some(&text))
        .await
        .map_err(HttpError::from)?;
    if let Ok(mut guard) = state.gates.lock() {
        guard.remove(&session.id);
    }
    Ok(Json(session_scope_view(&state, &session.id).await?))
}

/// `DELETE /api/sessions/{id}/scope`：清除会话级覆盖，恢复继承全局 `tools.target_scope`。
pub async fn delete_session_scope(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    state
        .store
        .set_session_target_scope(&session.id, None)
        .await
        .map_err(HttpError::from)?;
    if let Ok(mut guard) = state.gates.lock() {
        guard.remove(&session.id);
    }
    Ok(Json(session_scope_view(&state, &session.id).await?))
}

/// `GET /api/usage?session_id=&run_id=`：按角色与本地/云端汇总的用量。
pub async fn get_usage(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let session_id = query.get("session_id").map(String::as_str);
    let run_id = query.get("run_id").map(String::as_str);
    let rows = state
        .store
        .usage_summary(session_id, run_id)
        .await
        .map_err(HttpError::from)?;
    let (local_percent, cloud_percent) = wc_store::usage::local_share_percent(&rows);
    let calls: i64 = rows.iter().map(|row| row.calls).sum();
    let input_tokens: i64 = rows.iter().map(|row| row.input_tokens).sum();
    let output_tokens: i64 = rows.iter().map(|row| row.output_tokens).sum();
    let cache_read_tokens: i64 = rows.iter().map(|row| row.cache_read_tokens).sum();
    let cost_usd: f64 = rows.iter().map(|row| row.cost_usd).sum();
    Ok(Json(json!({
        "rows": rows,
        "local_percent": local_percent,
        "cloud_percent": cloud_percent,
        "totals": {
            "calls": calls,
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
            "cache_read_tokens": cache_read_tokens,
            "cost_usd": (cost_usd * 1_000_000.0).round() / 1_000_000.0,
        },
    })))
}

/// `GET /api/sessions/{id}/roles`：会话级角色覆盖列表。
pub async fn get_session_roles(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let _ = resolve_session(&state, &session_id).await?;
    let overrides = state
        .store
        .list_session_roles(&session_id)
        .await
        .map_err(HttpError::from)?;
    let items: Vec<Value> = overrides
        .into_iter()
        .map(|(role, profile)| json!({ "role": role, "profile": profile }))
        .collect();
    Ok(Json(
        json!({ "session_id": session_id, "overrides": items }),
    ))
}

/// 一条会话级角色覆盖（`profile: null` 表示清除该角色的覆盖）。
#[derive(Debug, Deserialize)]
pub struct SessionRoleItem {
    pub role: String,
    #[serde(default)]
    pub profile: Option<String>,
}

/// `PUT /api/sessions/{id}/roles` 的请求体。
#[derive(Debug, Deserialize)]
pub struct SessionRolesBody {
    pub bindings: Vec<SessionRoleItem>,
}

/// `PUT /api/sessions/{id}/roles`：设置/清除会话级角色覆盖（只影响这个会话）。
pub async fn put_session_roles(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<SessionRolesBody>,
) -> Result<Json<Value>, HttpError> {
    let _ = resolve_session(&state, &session_id).await?;
    let profiles = state.store.list_profiles().await.map_err(HttpError::from)?;
    let mut problems = Vec::new();
    for item in &body.bindings {
        if Role::parse(item.role.trim()).is_none() {
            problems.push(FieldProblem::new(
                "role",
                format!("未知角色: {}", item.role),
            ));
            continue;
        }
        if let Some(profile_name) = item
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            match profiles.iter().find(|profile| profile.name == profile_name) {
                None => problems.push(FieldProblem::new(
                    "profile",
                    format!("profile 不存在: {profile_name}"),
                )),
                Some(profile) if !profile.enabled => problems.push(FieldProblem::new(
                    "profile",
                    format!("profile 已停用: {profile_name}"),
                )),
                Some(_) => {}
            }
        }
    }
    if !problems.is_empty() {
        return Err(validation(problems));
    }
    for item in &body.bindings {
        let Some(role) = Role::parse(item.role.trim()) else {
            continue;
        };
        let profile = item
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        state
            .store
            .set_session_role(&session_id, role.as_str(), profile)
            .await
            .map_err(HttpError::from)?;
    }
    get_session_roles(State(state), Path(session_id)).await
}

/// `POST /api/sessions/{id}/compact`：手动触发一次上下文压缩（调试图标；不修改已落库消息）。
pub async fn manual_compact(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    let runtime = load_runtime(&state, Some(&session_id)).await?;
    if !runtime.is_explicitly_bound(Role::Compactor) {
        return Err(validation(vec![FieldProblem::new(
            "role",
            "未绑定 compactor 角色，无法手动压缩",
        )]));
    }
    let settings = settings_map(&state).await?;
    let config = wc_agent::context::CompactionConfig::from_lookup(|key| settings.get(key).cloned());
    let context_window = runtime
        .executor_profile()
        .and_then(|profile| profile.context_window.or(profile.model_max_context))
        .map(|window| window as usize)
        .unwrap_or(wc_llm::catalog::default_context_window() as usize);
    let records = state
        .store
        .history(&session_id, 500)
        .await
        .map_err(HttpError::from)?;
    let messages: Vec<wc_llm::ChatMessage> = records
        .iter()
        .map(|row| {
            let role = wc_llm::Role::parse(&row.role).unwrap_or(wc_llm::Role::User);
            MessageContent::from_json(&row.content_json).to_chat_message(role)
        })
        .collect();
    let count = messages.len();
    let (outcome, stats) =
        wc_agent::force_compact(&runtime, &config, context_window, messages).await;
    // 记用量与压缩行（与自动压缩同一张表，可在 /api/sessions/{id}/compactions 看到）。
    for stat in &stats {
        let priced = wc_llm::catalog::estimate_cost(&stat.model, &stat.usage);
        let _ = state
            .store
            .record_usage(wc_store::UsageRecord {
                session_id: Some(session_id.clone()),
                run_id: Some(format!("manual-compact-{}", wc_core::clock::now_ms())),
                role: stat.role.as_str().to_string(),
                model: Some(stat.model.clone()),
                input_tokens: stat.usage.input as i64,
                output_tokens: stat.usage.output as i64,
                cache_read_tokens: stat.usage.cache_read as i64,
                cost_usd: priced.map(|(cost, _)| cost),
                price_version: priced.map(|(_, version)| version.to_string()),
                status: if stat.degraded() { "fallback" } else { "ok" }.to_string(),
                is_local: stat.is_local,
                profile_id: None,
            })
            .await;
    }
    let status = match outcome.status {
        wc_agent::CompactionStatus::Done => "done",
        wc_agent::CompactionStatus::Skipped => "skipped",
    };
    let _ = state
        .store
        .record_compaction(wc_store::NewCompaction {
            session_id: session_id.clone(),
            run_id: None,
            manager: "execution".to_string(),
            threshold: outcome.threshold as i64,
            tokens_before: Some(outcome.tokens_before as i64),
            tokens_after: Some(outcome.tokens_after as i64),
            messages_before: Some(outcome.messages_before as i64),
            messages_after: Some(outcome.messages_after as i64),
            status: status.to_string(),
            reason: outcome.reason.clone(),
        })
        .await;
    Ok(Json(json!({
        "session_id": session_id,
        "workdir": session.cwd,
        "manager": "execution",
        "status": status,
        "reason": outcome.reason,
        "threshold": outcome.threshold,
        "tokens_before": outcome.tokens_before,
        "tokens_after": outcome.tokens_after,
        "messages_in": count,
        "messages_before": outcome.messages_before,
        "messages_after": outcome.messages_after,
        "chunks": outcome.chunks,
        "degraded": outcome.degraded,
        "summary_preview": outcome.summary.chars().take(400).collect::<String>(),
        "calls": stats.len(),
    })))
}
