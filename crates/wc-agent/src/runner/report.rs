//! 运行结束时把完成报告落库为 assistant 消息并发布 `system.report` 事件。
//!
//! 报告的数据模型与生成逻辑在 `crate::report`（供服务端复用）；本模块只负责
//! 「取数据 → 生成 → 落库 → 发事件」。

use super::*;
use crate::messages::MessageContent;
use crate::report::{ReportInput, ReportUsage, build_run_report};

/// 从会话历史中取最近一条用户目标（截断，脱敏交给 `build_run_report`）。
pub(super) fn latest_user_objective(rows: &[crate::store::MessageRecord]) -> Option<String> {
    rows.iter().rev().find(|row| row.role == "user").and_then(|row| {
        let value: Value = serde_json::from_str(&row.content_json).ok()?;
        let text = value
            .get("text")
            .and_then(Value::as_str)?
            .trim()
            .chars()
            .take(200)
            .collect::<String>();
        (!text.is_empty()).then_some(text)
    })
}

/// 运行结束时生成并落库完成报告 + 发布 `system.report` 事件。
pub(super) async fn emit_run_report(
    spec: &RunSpec,
    final_status: &str,
    final_error: Option<&str>,
    turns: usize,
    usage: Usage,
    started: Instant,
) {
    if spec.subagent_id.is_some() {
        return;
    }
    let tasks = spec
        .store
        .board_list_tasks(&spec.root_session_id)
        .await
        .unwrap_or_default();
    let facts = spec
        .store
        .board_list_facts(&spec.root_session_id)
        .await
        .unwrap_or_default();
    let evidence_ids = spec
        .store
        .evidence_for_run(&spec.run_id)
        .await
        .unwrap_or_default();
    let history = spec.store.history(&spec.session_id, 30).await.unwrap_or_default();
    let report = build_run_report(ReportInput {
        run_id: spec.run_id.clone(),
        outcome: final_status.to_string(),
        error: final_error.map(str::to_string),
        turns,
        duration_ms: started.elapsed().as_millis() as u64,
        usage: ReportUsage {
            input: usage.input,
            output: usage.output,
            cache_read: usage.cache_read,
            cache_creation: usage.cache_creation,
            total: usage.total(),
        },
        objective: latest_user_objective(&history),
        tasks,
        facts,
        evidence_ids,
        generated_at: wc_core::clock::now_rfc3339(),
        regenerated: false,
    });
    let content_json = MessageContent::report(report.clone()).to_json();
    match spec
        .store
        .append_message(
            &spec.session_id,
            Some(&spec.run_id),
            "assistant",
            &content_json,
            None,
            None,
            Some("report"),
        )
        .await
    {
        Ok(record) => {
            publish(
                spec,
                Channel::System,
                "report",
                "run_manager",
                json!({
                    "message_id": record.id,
                    "outcome": report.outcome,
                    "conclusion": report.conclusion,
                    "regenerated": false,
                }),
            );
        }
        Err(error) => {
            tracing::warn!(%error, "完成报告落库失败");
        }
    }
}
