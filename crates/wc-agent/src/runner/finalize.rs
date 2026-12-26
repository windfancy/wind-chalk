//! 由 `runner.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// 运行级墙钟超时是否已到（`limits.run_timeout_minutes`）。
pub(super) fn run_timeout_reached(spec: &RunSpec, started: Instant) -> bool {
    spec.run_timeout
        .is_some_and(|limit| started.elapsed() >= limit)
}

/// 墙钟超时收尾：发 notice 并终态 `budget_exhausted`（§5.6）。
pub(super) async fn finalize_run_timeout(
    spec: &RunSpec,
    turns: usize,
    usage: Usage,
    started: Instant,
) -> RunOutcome {
    let seconds = spec.run_timeout.map(|limit| limit.as_secs()).unwrap_or(0);
    publish(
        spec,
        Channel::System,
        "notice",
        "run_manager",
        json!({
            "code": "budget_exhausted",
            "text": format!("运行超过墙钟上限（{seconds} 秒），已收尾结束"),
            "level": "warn",
        }),
    );
    finalize(
        spec,
        "budget_exhausted",
        Some(format!("运行超过墙钟上限（{seconds} 秒）")),
        turns,
        usage,
        started,
    )
    .await
}

pub(super) async fn finalize(
    spec: &RunSpec,
    status: &'static str,
    error: Option<String>,
    turns: usize,
    usage: Usage,
    started: Instant,
) -> RunOutcome {
    // 失败/超时/取消/预算耗尽等非正常结束 → 记录执行错误情报；paused 属正常暂停不报错误级。
    if let Some(error) = &error {
        let summary: String = error.chars().take(600).collect();
        let (code, level) = match status {
            "failed" => ("run.failed", "error"),
            "cancelled" => ("run.cancelled", "warn"),
            "paused" => ("run.paused", "info"),
            "budget_exhausted" => ("run.budget_exhausted", "warn"),
            _ => ("run.finished_with_error", "warn"),
        };
        publish(
            spec,
            Channel::System,
            "notice",
            "run_manager",
            json!({
                "code": code,
                "text": format!("运行结束（{status}）：{summary}"),
                "level": level,
            }),
        );
        board_event(
            spec,
            "execution_error",
            None,
            format!("运行结束（{status}）：{error}"),
            "system",
        );
    }
    // 成功结束且非子代理 → 先用 memory 角色抽取记忆（只出候选），再发 done：
    // 让 memory.extracted 通知在 done 之前落到通道，按 done 停止消费的客户端不会漏。
    if status == "completed" && spec.subagent_id.is_none() {
        extract_memory(spec, turns).await;
    }
    let mut final_status = status;
    let mut final_error = error.clone();
    if let Err(store_error) = spec
        .store
        .set_run_status(&spec.run_id, status, error.as_deref())
        .await
    {
        // 状态落库失败不能照旧报成功：如实发错误事件，让客户端可恢复（避免 DB 仍 running 却收到 done）。
        tracing::error!(%store_error, "更新运行状态失败");
        final_status = "failed";
        final_error = Some(format!(
            "运行状态落库失败：{}",
            wc_core::redact::scrub_secrets(&store_error.to_string())
        ));
        publish(
            spec,
            Channel::System,
            "error",
            "run_manager",
            json!({
                "code": "run_status_persist_failed",
                "text": final_error.clone().unwrap_or_default(),
                "level": "error",
            }),
        );
    }
    emit_run_state(spec, Some("running"), final_status, final_error.as_deref());
    // 落库确定性完成报告并发布 system.report（在 system.done 之前，客户端消费到 done 时报告已可见）。
    emit_run_report(spec, final_status, final_error.as_deref(), turns, usage, started).await;
    publish(
        spec,
        Channel::System,
        "done",
        "run_manager",
        json!({
            "outcome": final_status,
            "turns": turns,
            "duration_ms": started.elapsed().as_millis() as u64,
            "usage": {
                "input": usage.input,
                "output": usage.output,
                "cache_read": usage.cache_read,
                "cache_creation": usage.cache_creation,
            },
            "error": final_error.as_deref().map(wc_core::redact::scrub_secrets),
        }),
    );
    // 让「运行结束」与「通道事件已落库」对调用方一致：否则紧随其后的查询会漏掉最后几条。
    if let Err(error) = spec.channel.flush().await {
        tracing::warn!(%error, "通道刷新失败（事件可能未落库）");
    }
    RunOutcome {
        status: final_status,
        error: final_error,
        turns,
        tokens: usage.total(),
    }
}
