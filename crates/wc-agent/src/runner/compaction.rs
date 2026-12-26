//! 由 `runner.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// 执行一次压缩并发布通道事件；返回是否有变化。
pub(super) async fn compact_now(
    spec: &RunSpec,
    roles: &Arc<wc_llm::ModelRuntime>,
    tool_specs: &[ToolSpec],
    messages: &mut Vec<ChatMessage>,
    system_text: &str,
    force: bool,
    turn: usize,
) -> bool {
    let config = spec.compaction;
    let threshold = config.threshold(spec.context_window);
    let tokens_before = crate::context::request_tokens(system_text, tool_specs, messages);
    publish(
        spec,
        Channel::Context,
        "compaction.started",
        "execution_manager",
        json!({
            "manager": ManagerKind::Execution.as_str(),
            "threshold": threshold,
            "tokens_before": tokens_before,
            "forced": force,
        }),
    );

    // 低于阈值时只记录判定，不构造视图也不调 compactor（判定口径=实际发给 provider 的原始视图）。
    if !force && !crate::context::should_compact(&config, spec.context_window, tokens_before) {
        let outcome =
            CompactionOutcome::skipped("below_threshold", threshold, tokens_before, messages.len());
        publish_compaction(spec, ManagerKind::Execution, &outcome);
        record_compaction_row(spec, ManagerKind::Execution, &outcome).await;
        return false;
    }

    // system prompt 不进压缩（它本身是固定前缀）；压完再摆回去。
    let mut view = ContextView {
        manager: ManagerKind::Execution,
        context_window: spec.context_window,
        messages: if messages.len() > 1 {
            messages.split_off(1)
        } else {
            Vec::new()
        },
        last_compaction: None,
    };
    let pinned = PinnedItems::from_messages(&view.messages);
    let (mut outcome, stats) = view
        .maybe_compact(roles, &config, system_text, tool_specs, &pinned, force)
        .await;
    let mut restored = Vec::with_capacity(view.messages.len() + 1);
    restored.push(ChatMessage::system(system_text.to_string()));
    restored.extend(view.messages);
    *messages = restored;
    // 缓存友好：只在压缩边界（前缀本就会重写）按设置折叠一次更早的大工具输出；
    // 日常轮次绝不逐轮滑动折叠，否则前缀每轮变化导致缓存命中率降到 80% 左右。
    if outcome.status == CompactionStatus::Done {
        *messages = crate::context::fold_old_tool_results(
            messages,
            spec.keep_recent_tool_results,
            spec.fold_tool_result_min_chars,
        );
        outcome.tokens_after = crate::context::request_tokens(system_text, tool_specs, messages);
        outcome.messages_after = messages.len();
    }

    for stat in &stats {
        record_call(spec, stat, Some(turn)).await;
    }
    publish_compaction(spec, ManagerKind::Execution, &outcome);
    record_compaction_row(spec, ManagerKind::Execution, &outcome).await;
    outcome.status == CompactionStatus::Done
}

/// 写 `context_compactions` 表（§6.1）。
pub(super) async fn record_compaction_row(
    spec: &RunSpec,
    manager: ManagerKind,
    outcome: &CompactionOutcome,
) {
    let status = match outcome.status {
        CompactionStatus::Done => "done",
        CompactionStatus::Skipped => "skipped",
    };
    if let Err(error) = spec
        .store
        .record_compaction(crate::store::SaveCompaction {
            session_id: spec.session_id.clone(),
            run_id: Some(spec.run_id.clone()),
            manager: manager.as_str().to_string(),
            threshold: outcome.threshold as i64,
            tokens_before: Some(outcome.tokens_before as i64),
            tokens_after: Some(outcome.tokens_after as i64),
            messages_before: Some(outcome.messages_before as i64),
            messages_after: Some(outcome.messages_after as i64),
            status: status.to_string(),
            reason: outcome.reason.clone(),
        })
        .await
    {
        tracing::warn!(%error, "压缩记录落库失败");
    }
}

pub(super) fn compaction_event_kind(status: CompactionStatus) -> &'static str {
    match status {
        CompactionStatus::Done => "compaction.done",
        CompactionStatus::Skipped => "compaction.skipped",
    }
}

pub(super) fn publish_compaction(
    spec: &RunSpec,
    manager: ManagerKind,
    outcome: &CompactionOutcome,
) {
    let kind = compaction_event_kind(outcome.status);
    let reason = outcome.reason.clone();
    publish(
        spec,
        Channel::Context,
        kind,
        "execution_manager",
        json!({
            "manager": manager.as_str(),
            "threshold": outcome.threshold,
            "tokens_before": outcome.tokens_before,
            "tokens_after": outcome.tokens_after,
            "messages_before": outcome.messages_before,
            "messages_after": outcome.messages_after,
            "chunks": outcome.chunks,
            "degraded": outcome.degraded,
            "escalated_to": outcome.escalated_to,
            "fallbacks": outcome.fallbacks,
            "reason": reason,
            "summary_preview": truncate_text(&outcome.summary, 200),
        }),
    );
}

/// 把排队输入（steer / followup）注入上下文；返回注入条数。
///
/// 逐条通过 `append_queued_message` 在单事务内写 `messages` 并标记 `run_queue.consumed_at`：
/// 落库失败整体回滚、队列不被消费、消息不丢。
pub(super) async fn inject_queued(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    kinds: &[&str],
) -> usize {
    let queued = match spec.store.take_queued_inputs(&spec.session_id, kinds).await {
        Ok(items) => items,
        Err(error) => {
            tracing::warn!(%error, "读取排队输入失败");
            return 0;
        }
    };
    let mut count = 0usize;
    for item in queued {
        let content = MessageContent::from_json(&item.content_json);
        let text = if content.text.is_empty() {
            item.content_json.clone()
        } else {
            content.text.clone()
        };
        match spec
            .store
            .append_queued_message(
                &spec.session_id,
                Some(&spec.run_id),
                "user",
                &MessageContent::text(&text).to_json(),
                &[item.id],
            )
            .await
        {
            Ok(_) => {
                messages.push(ChatMessage::user(text));
                count += 1;
            }
            Err(error) => {
                tracing::warn!(%error, queued_id = item.id, "排队输入落库失败，已回滚保留在队列");
            }
        }
    }
    count
}
