//! 由 `api.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// `GET /api/approvals/history?session_id=&limit=`：审批决定审计（含 decided_by）。
pub async fn list_approval_history(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let session_id = query
        .get("session_id")
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty());
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(50);
    let decisions = state
        .store
        .list_approval_decisions(session_id, limit)
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({ "decisions": decisions })))
}

/// `GET /api/approvals?session_id=`：列出挂起的审批。
pub async fn list_approvals(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let session_filter = query.get("session_id").cloned();
    // 过期清理时限读当前设置（`tools.approval_timeout_seconds`），与 agent 侧的真实超时一致。
    let timeout = settings_map(&state)
        .await
        .map(|settings| {
            std::time::Duration::from_secs(
                settings::int_or(
                    settings.get("tools.approval_timeout_seconds"),
                    "tools.approval_timeout_seconds",
                )
                .max(1) as u64,
            )
        })
        .unwrap_or_else(|_| std::time::Duration::from_secs(600));
    let items: Vec<Value> = state
        .approvals
        .list_pending(timeout)
        .into_iter()
        .filter(|pending| match &session_filter {
            Some(session) => &pending.request.session_id == session,
            None => true,
        })
        .map(|pending| {
            json!({
                "approval_id": pending.request.approval_id,
                "session_id": pending.request.session_id,
                "run_id": pending.request.run_id,
                "tool_call_id": pending.request.tool_call_id,
                "tool_name": pending.request.tool_name,
                "args": pending.request.args,
                "args_hash": pending.request.args_hash,
                "risk": pending.request.risk,
                "rule_hit": pending.request.rule_hit,
                "scope_key": pending.request.scope_key,
                "created_at_ms": pending.created_at,
            })
        })
        .collect();
    Ok(Json(json!({ "approvals": items })))
}

/// `POST /api/approvals/{id}/decide` 的请求体。
#[derive(Debug, Deserialize)]
pub struct DecideApprovalBody {
    /// `allow_once` / `allow_session` / `deny`。
    pub decision: String,
    /// 必须回显挂起时的 `args_hash`（不匹配 → 409 `E_APPROVAL_STALE`）。
    pub args_hash: String,
}

/// `POST /api/approvals/{id}/decide`：人工做决定。
pub async fn decide_approval(
    State(state): State<Arc<AppState>>,
    Path(approval_id): Path<String>,
    Json(body): Json<DecideApprovalBody>,
) -> Result<Json<Value>, HttpError> {
    let Some(decision) = wc_tools::ApprovalDecision::parse(&body.decision) else {
        return Err(validation(vec![FieldProblem::new(
            "decision",
            "decision 只能是 allow_once / allow_session / deny",
        )]));
    };
    let summary = state
        .approvals
        .resolve(&approval_id, decision, &body.args_hash)
        .map_err(|error| {
            let api: ApiError = error.into();
            HttpError(api)
        })?;
    Ok(Json(json!({ "resolved": summary })))
}

/// `GET /api/trust`：项目目录信任记录。
pub async fn get_trust(State(state): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    Ok(Json(
        json!({ "trusted": crate::trust::read_trust(&state.paths) }),
    ))
}

/// `PUT /api/trust` 的请求体。
#[derive(Debug, Deserialize)]
pub struct TrustBody {
    pub dir: String,
    #[serde(default)]
    pub approve: bool,
}

/// `PUT /api/trust`：信任/撤销某个工作目录。
///
/// 信任键 = 规范化目录 + `sha256(项目配置内容)`；内容变了哈希就变，旧记录自动失效。
pub async fn put_trust(
    State(state): State<Arc<AppState>>,
    Json(body): Json<TrustBody>,
) -> Result<Json<Value>, HttpError> {
    let dir_text = body.dir.trim().to_string();
    if dir_text.is_empty() {
        return Err(validation(vec![FieldProblem::new("dir", "dir 不能为空")]));
    }
    let dir =
        std::fs::canonicalize(&dir_text).unwrap_or_else(|_| std::path::PathBuf::from(&dir_text));
    let records = if body.approve {
        crate::trust::approve(&state.paths, &dir)
    } else {
        crate::trust::revoke(&state.paths, &dir)
    }
    .map_err(|error| {
        HttpError::new(
            ErrorCode::HomeNotWritable,
            format!("写入 trust.json 失败: {error}"),
        )
    })?;
    Ok(Json(json!({ "trusted": records })))
}

// ---------------------------------------------------------------- 问答通道（§5.5）

/// `GET /api/questions?session_id=`：列出挂起的提问（顺带清理过期行）。
pub async fn list_questions(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let _ = state
        .store
        .prune_expired_questions(&wc_core::clock::now_rfc3339())
        .await;
    let session_filter = query.get("session_id").map(String::as_str);
    let timeout = settings_map(&state)
        .await
        .map(|settings| {
            std::time::Duration::from_secs(
                settings::int_or(
                    settings.get("limits.question_timeout_seconds"),
                    "limits.question_timeout_seconds",
                )
                .max(1) as u64,
            )
        })
        .unwrap_or_else(|_| std::time::Duration::from_secs(1800));
    let db_pending: std::collections::HashSet<String> = state
        .store
        .list_pending_questions(session_filter)
        .await
        .map_err(HttpError::from)?
        .into_iter()
        .map(|row| row.id)
        .collect();
    let items: Vec<Value> = state
        .questions
        .list_pending(session_filter, timeout)
        .into_iter()
        .filter(|pending| db_pending.contains(&pending.request.question_id))
        .map(|pending| {
            json!({
                "question_id": pending.request.question_id,
                "session_id": pending.request.session_id,
                "run_id": pending.request.run_id,
                "tool_call_id": pending.request.tool_call_id,
                "prompt": pending.request.prompt,
                "expires_at_ms": pending.request.expires_at_ms,
                "created_at_ms": pending.created_at_ms,
            })
        })
        .collect();
    Ok(Json(json!({ "questions": items })))
}

/// `POST /api/questions/{id}/answer` 的请求体。
#[derive(Debug, Deserialize)]
pub struct AnswerQuestionBody {
    pub answer: String,
}

/// `POST /api/questions/{id}/answer`：回答一条挂起的提问。
pub async fn answer_question(
    State(state): State<Arc<AppState>>,
    Path(question_id): Path<String>,
    Json(body): Json<AnswerQuestionBody>,
) -> Result<Json<Value>, HttpError> {
    let answer = body.answer.trim().to_string();
    if answer.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "answer",
            "answer 不能为空",
        )]));
    }
    let summary = state
        .questions
        .answer(&question_id, answer)
        .map_err(|error| {
            let api: ApiError = error.into();
            HttpError(api)
        })?;
    Ok(Json(json!({ "resolved": summary })))
}

// ---------------------------------------------------------------- 记忆 L1–L3（M5）

/// `GET /api/approvals/approver`：approver 角色与模型自动审批配置摘要（审批工作台展示）。
pub async fn get_approver_status(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, HttpError> {
    Ok(Json(crate::approver::approver_status(&state).await))
}
