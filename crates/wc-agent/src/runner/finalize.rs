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
    // 失败/超时等非正常结束 → 记录执行错误情报，供后续模型/用户排查。
    if let Some(error) = &error {
        let summary: String = error.chars().take(600).collect();
        publish(
            spec,
            Channel::System,
            "notice",
            "run_manager",
            json!({
                "code": "run.failed",
                "text": format!("运行结束（{status}）：{summary}"),
                "level": "error",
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
    if let Err(store_error) = spec
        .store
        .set_run_status(&spec.run_id, status, error.as_deref())
        .await
    {
        tracing::warn!(%store_error, "更新运行状态失败");
    }
    emit_run_state(spec, Some("running"), status, error.as_deref());
    publish(
        spec,
        Channel::System,
        "done",
        "run_manager",
        json!({
            "outcome": status,
            "turns": turns,
            "duration_ms": started.elapsed().as_millis() as u64,
            "usage": {
                "input": usage.input,
                "output": usage.output,
                "cache_read": usage.cache_read,
            },
            "error": error.as_deref().map(wc_core::redact::scrub_secrets),
        }),
    );
    // 让「运行结束」与「通道事件已落库」对调用方一致：否则紧随其后的查询会漏掉最后几条。
    if let Err(error) = spec.channel.flush().await {
        tracing::warn!(%error, "通道刷新失败（事件可能未落库）");
    }
    RunOutcome {
        status,
        error,
        turns,
        tokens: usage.total(),
    }
}
