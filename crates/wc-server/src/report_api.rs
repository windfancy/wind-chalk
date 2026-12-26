//! 历史会话「补生成完成报告」接口：基于已落库数据确定性生成，不额外调用 LLM。

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
use wc_channel::{ChannelStore, NewChannelMessage};
use wc_core::{Channel, ChannelFilter};

use wc_agent::board::{BoardTask as AgentBoardTask, ExplorationFact as AgentFact};
use wc_agent::report::{REPORT_CONTENT_KIND, ReportInput, ReportUsage, build_run_report};
use wc_agent::MessageContent;

use crate::api::resolve_session;
use crate::error::HttpError;
use crate::state::AppState;

/// `POST /api/sessions/{id}/report`：为历史会话补生成一份完成报告（assistant 消息 + `system.report` 事件）。
pub async fn regenerate_session_report(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    let history = state
        .store
        .history(&session.id, 30)
        .await
        .map_err(HttpError::from)?;
    let objective = history
        .iter()
        .rev()
        .find(|row| row.role == "user")
        .and_then(|row| {
            let value: Value = serde_json::from_str(&row.content_json).ok()?;
            value
                .get("text")
                .and_then(Value::as_str)
                .map(|text| text.trim().chars().take(200).collect::<String>())
                .filter(|text| !text.is_empty())
        });

    let task_rows = state
        .store
        .list_board_tasks(&session.id)
        .await
        .map_err(HttpError::from)?;
    let tasks: Vec<AgentBoardTask> = task_rows
        .into_iter()
        .map(|row| AgentBoardTask {
            id: row.id,
            session_id: row.session_id,
            run_id: row.run_id,
            plan_node_key: row.plan_node_key,
            title: row.title,
            description: row.description,
            acceptance: row.acceptance,
            status: row.status,
            owner: row.owner,
            priority: row.priority,
            result_summary: row.result_summary,
            review_note: row.review_note,
            created_by: row.created_by,
            created_at: row.created_at,
            updated_at: row.updated_at,
            position: row.position,
        })
        .collect();

    let fact_rows = state
        .store
        .list_exploration_facts(&session.id, 100)
        .await
        .map_err(HttpError::from)?;
    let facts: Vec<AgentFact> = fact_rows
        .into_iter()
        .map(|row| AgentFact {
            id: row.id,
            node_key: row.node_key,
            kind: row.kind,
            fact_type: row.fact_type,
            content: row.content,
            asset_ids: row.asset_ids,
            evidence_ids: row.evidence_ids,
            source: row.source,
            created_at: row.created_at,
        })
        .collect();

    let evidence_rows = state
        .store
        .evidence_for_session(&session.id)
        .await
        .map_err(HttpError::from)?;
    let evidence_ids: Vec<String> = evidence_rows
        .into_iter()
        .map(|row| row.id)
        .take(12)
        .collect();

    let done_events = state
        .store
        .read_after(
            &session.id,
            0,
            &ChannelFilter {
                channel: Some(Channel::System),
                kind: Some("done".to_string()),
                ..Default::default()
            },
            200,
        )
        .await
        .unwrap_or_default();
    let last_done = done_events.last();
    let payload = last_done.map(|item| &item.payload);
    let outcome = payload
        .and_then(|value| value.get("outcome").or_else(|| value.get("status")))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let error = payload
        .and_then(|value| value.get("error"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let turns = payload
        .and_then(|value| value.get("turns"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let duration_ms = payload
        .and_then(|value| value.get("duration_ms"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let usage_value = payload.and_then(|value| value.get("usage"));
    let usage = ReportUsage {
        input: usage_value.and_then(|v| v.get("input")).and_then(Value::as_u64).unwrap_or(0),
        output: usage_value.and_then(|v| v.get("output")).and_then(Value::as_u64).unwrap_or(0),
        cache_read: usage_value.and_then(|v| v.get("cache_read")).and_then(Value::as_u64).unwrap_or(0),
        cache_creation: usage_value.and_then(|v| v.get("cache_creation")).and_then(Value::as_u64).unwrap_or(0),
        total: 0,
    };
    let usage = ReportUsage {
        total: usage.input + usage.output,
        ..usage
    };

    let report = build_run_report(ReportInput {
        run_id: last_done
            .and_then(|item| item.run_id.clone())
            .unwrap_or_else(|| "-".to_string()),
        outcome,
        error,
        turns,
        duration_ms,
        usage,
        objective,
        tasks,
        facts,
        evidence_ids,
        generated_at: wc_core::clock::now_rfc3339(),
        regenerated: true,
    });
    let content_json = MessageContent::report(report.clone()).to_json();
    let record = state
        .store
        .append_message(
            &session.id,
            last_done.and_then(|item| item.run_id.as_deref()),
            "assistant",
            &content_json,
            None,
            None,
            Some("report"),
        )
        .await
        .map_err(HttpError::from)?;
    let mut event = NewChannelMessage::new(
        session.id.clone(),
        Channel::System,
        "report",
        "run_manager",
        json!({
            "message_id": record.id,
            "outcome": report.outcome,
            "conclusion": report.conclusion,
            "regenerated": true,
        }),
    );
    if let Some(run_id) = last_done.and_then(|item| item.run_id.clone()) {
        event = event.with_run(run_id);
    }
    let _ = state.writer.publish(event);
    let _ = state.writer.flush().await;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "kind": REPORT_CONTENT_KIND, "message_id": record.id, "report": report })),
    ))
}
