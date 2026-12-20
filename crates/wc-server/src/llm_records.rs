//! LLM 请求记录：把每次模型调用（请求/响应/用量/耗时）落库，供审计与排查。
//!
//! 由 `ModelRuntime` 的记录器回调捕获；写入时做密钥脱敏与长度截断，并按
//! `llm.records.max_rows` 自动保留最近 N 条。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, Query, State};
use serde_json::{Value, json};

use wc_core::ErrorCode;
use wc_llm::{LlmRecord, LlmRecorder, ModelRuntime};
use wc_store::{LlmRecordFilter, NewLlmRecord, SqliteStore};

use crate::error::HttpError;
use crate::state::AppState;

#[derive(Debug, Default)]
struct RunRecordContext {
    run_id: Option<String>,
    subagent_id: Option<String>,
}

/// 落到 SQLite 的记录器。
pub struct SqliteLlmRecorder {
    store: Arc<SqliteStore>,
    session_id: Option<String>,
    run_ctx: Mutex<RunRecordContext>,
    max_rows: usize,
    max_chars: usize,
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("…[已截断]");
    out
}

impl LlmRecorder for SqliteLlmRecorder {
    fn set_run(&self, run_id: Option<&str>, subagent_id: Option<&str>) {
        if let Ok(mut ctx) = self.run_ctx.lock() {
            ctx.run_id = run_id.map(str::to_string);
            ctx.subagent_id = subagent_id.map(str::to_string);
        }
    }

    fn record(&self, record: LlmRecord) {
        let (run_id, subagent_id) = match self.run_ctx.lock() {
            Ok(ctx) => (ctx.run_id.clone(), ctx.subagent_id.clone()),
            Err(_) => (None, None),
        };
        let store = self.store.clone();
        let session_id = self.session_id.clone();
        let max_rows = self.max_rows;
        let max_chars = self.max_chars;
        tokio::spawn(async move {
            let request_json = serde_json::to_string(&record.request)
                .unwrap_or_else(|error| format!("{{\"serialize_error\":\"{error}\"}}"));
            let request_json =
                truncate_chars(&wc_core::redact::scrub_secrets(&request_json), max_chars);
            let response_text = truncate_chars(
                &wc_core::redact::scrub_secrets(&record.response_text),
                max_chars,
            );
            let tool_calls_json = serde_json::to_string(&record.tool_calls)
                .ok()
                .map(|text| truncate_chars(&wc_core::redact::scrub_secrets(&text), max_chars));
            let input = NewLlmRecord {
                session_id,
                run_id,
                subagent_id,
                role: record.role,
                profile: Some(record.profile),
                model: Some(record.model),
                request_json,
                response_text: Some(response_text),
                tool_calls_json,
                input_tokens: record.input_tokens as i64,
                output_tokens: record.output_tokens as i64,
                duration_ms: record.duration_ms as i64,
                status: record.status,
                error: record
                    .error
                    .map(|error| wc_core::redact::scrub_secrets(&error)),
            };
            if let Err(error) = store.insert_llm_record(input, max_rows).await {
                tracing::warn!(%error, "写入 LLM 请求记录失败");
            }
        });
    }
}

/// 按设置把记录器挂到运行时（关闭时不挂）。
pub async fn attach_to_runtime(
    state: &Arc<AppState>,
    runtime: &mut ModelRuntime,
    session_id: Option<&str>,
) {
    let enabled = wc_core::settings::bool_or(
        Some(&crate::notify::effective_setting(state, "llm.records.enabled").await),
        "llm.records.enabled",
    );
    if !enabled {
        return;
    }
    let max_rows = wc_core::settings::int_or(
        Some(&crate::notify::effective_setting(state, "llm.records.max_rows").await),
        "llm.records.max_rows",
    )
    .clamp(10, 100_000) as usize;
    let max_chars = wc_core::settings::int_or(
        Some(&crate::notify::effective_setting(state, "llm.records.max_chars").await),
        "llm.records.max_chars",
    )
    .clamp(1_000, 5_000_000) as usize;
    runtime.set_recorder(Some(Arc::new(SqliteLlmRecorder {
        store: state.store.clone(),
        session_id: session_id.map(str::to_string),
        run_ctx: Mutex::new(RunRecordContext::default()),
        max_rows,
        max_chars,
    })));
}

/// `GET /api/llm-records?session_id=&run_id=&role=&limit=`
pub async fn list_llm_records(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(100);
    let filter = LlmRecordFilter {
        session_id: query.get("session_id").cloned(),
        run_id: query.get("run_id").cloned(),
        role: query.get("role").cloned(),
        limit,
    };
    let records = state
        .store
        .list_llm_records(filter)
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({ "records": records })))
}

/// `GET /api/llm-records/{id}`：单条完整记录。
pub async fn get_llm_record(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let id = id
        .parse::<i64>()
        .map_err(|_| HttpError::new(ErrorCode::Validation, format!("非法记录 id: {id}")))?;
    let row = state
        .store
        .get_llm_record(id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "模型记录不存在"))?;
    let request: Value = serde_json::from_str(&row.request_json)
        .unwrap_or_else(|_| Value::String(row.request_json.clone()));
    let tool_calls: Value = row
        .tool_calls_json
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| json!([]));
    Ok(Json(json!({
        "id": row.id,
        "session_id": row.session_id,
        "run_id": row.run_id,
        "subagent_id": row.subagent_id,
        "role": row.role,
        "profile": row.profile,
        "model": row.model,
        "request": request,
        "response_text": row.response_text,
        "tool_calls": tool_calls,
        "input_tokens": row.input_tokens,
        "output_tokens": row.output_tokens,
        "duration_ms": row.duration_ms,
        "status": row.status,
        "error": row.error,
        "created_at": row.created_at,
    })))
}

/// `DELETE /api/llm-records?session_id=`：清空记录。
pub async fn delete_llm_records(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let session_id = query
        .get("session_id")
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty());
    let deleted = state
        .store
        .delete_llm_records(session_id)
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({ "deleted": deleted })))
}
