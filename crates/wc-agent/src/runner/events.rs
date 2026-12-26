//! 由 `runner.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// 记录运行过程流水（0.1.1 A6）：发到 `system.notice{code:"board.event"}`，不写关键情报共享。
/// 关键情报共享只放用户/模型主动标注的 fact/risk/insight/decision；过程记录属于通道。
pub(super) fn board_event(
    spec: &RunSpec,
    kind: &str,
    task_id: Option<&str>,
    content: String,
    source: &str,
) {
    if !spec.board_tools {
        return;
    }
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return;
    }
    let content: String = trimmed.chars().take(1200).collect();
    publish(
        spec,
        Channel::System,
        "notice",
        "board",
        json!({
            "code": "board.event",
            "text": content,
            "level": if kind == "execution_error" || kind == "problem" { "warn" } else { "info" },
            "event_kind": kind,
            "task_id": task_id,
            "source": source,
        }),
    );
}

/// 记一次角色调用：发 `system.role.call` 事件 + 用量入账。
pub(super) async fn record_call(spec: &RunSpec, stats: &CallStats, turn: Option<usize>) {
    publish(
        spec,
        Channel::System,
        "role.call",
        "run_manager",
        stats.to_event_payload(turn),
    );
    let priced = wc_llm::catalog::estimate_cost_with_pricing(
        &stats.model,
        &stats.usage,
        stats.pricing.as_ref(),
    );
    let entry = UsageEntry {
        session_id: Some(spec.session_id.clone()),
        run_id: Some(spec.run_id.clone()),
        role: stats.role.as_str().to_string(),
        model: Some(stats.model.clone()),
        input_tokens: stats.usage.input as i64,
        output_tokens: stats.usage.output as i64,
        cache_read_tokens: stats.usage.cache_read as i64,
        cache_creation_tokens: stats.usage.cache_creation as i64,
        cost_usd: priced.as_ref().map(|(cost, _)| *cost),
        price_version: priced.as_ref().map(|(_, version)| version.clone()),
        status: if stats.degraded() { "fallback" } else { "ok" }.to_string(),
        is_local: stats.is_local,
    };
    if let Err(error) = spec.store.record_usage(entry).await {
        tracing::warn!(%error, "用量入账失败");
    }
}

pub(super) fn emit_run_state(spec: &RunSpec, from: Option<&str>, to: &str, reason: Option<&str>) {
    publish(
        spec,
        Channel::System,
        "run.state",
        "run_manager",
        json!({
            "run_id": spec.run_id,
            "from": from,
            "to": to,
            "reason": reason.map(wc_core::redact::scrub_secrets),
        }),
    );
}

pub(super) fn publish_error(spec: &RunSpec, error: &wc_llm::LlmError, stage: &str) {
    publish(
        spec,
        Channel::Execution,
        "error",
        "execution_manager",
        json!({
            "stage": stage,
            "category": if error.retryable() { "transient" } else { "permanent" },
            "retryable": error.retryable(),
            "code": error.code().as_str(),
            "message": truncate_text(&wc_core::redact::scrub_secrets(&error.summary()), 300),
        }),
    );
}

pub(super) fn publish(spec: &RunSpec, channel: Channel, kind: &str, actor: &str, payload: Value) {
    if !spec.channel.publish(
        NewChannelMessage::new(spec.session_id.clone(), channel, kind, actor, payload)
            .with_run(spec.run_id.clone()),
    ) {
        tracing::warn!("通道写线程已关闭，事件丢弃");
    }
}

/// 参数摘要（展示/去重用的短摘要；**不是**审批用的密码学哈希，后者在 M4 落地）。
pub(super) fn digest_args(arguments: &str) -> String {
    let trimmed = arguments.trim();
    if trimmed.is_empty() {
        return "-".to_string();
    }
    let compact: String = trimmed.chars().filter(|ch| !ch.is_whitespace()).collect();
    truncate_text(&compact, 80)
}

pub(super) fn truncate_text(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        text.chars().take(limit).collect::<String>() + "…"
    }
}
