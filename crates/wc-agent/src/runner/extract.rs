//! 由 `runner.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// 发一条记忆抽取尝试/跳过事件（0.1.1：让记忆链路可观测）。
pub(super) fn memory_attempt_notice(spec: &RunSpec, skipped: bool, reason: &str) {
    publish(
        spec,
        Channel::System,
        "notice",
        "memory_manager",
        json!({
            "code": "memory.attempt",
            "text": if skipped { format!("记忆抽取跳过：{reason}") } else { format!("记忆抽取开始：{reason}") },
            "level": if skipped { "warn" } else { "info" },
            "skipped": skipped,
            "reason": reason,
        }),
    );
}

/// 成功结束后用 `memory` 角色抽取记忆（只出候选，L1/L2 直接合并）。
pub(super) async fn extract_memory(spec: &RunSpec, turns: usize) {
    if !spec.memory_enabled || !spec.memory_extract {
        memory_attempt_notice(spec, true, "memory.enabled=false 或子代理");
        return;
    }
    // 测试/未装配环境没有 store：静默跳过，不发 notice（保持无记忆配置的零副作用语义）。
    let (Some(store), Some(roles)) = (spec.memory.clone(), spec.roles.clone()) else {
        return;
    };
    // 未显式绑定 memory 时用当前激活模型兑底（记忆模块默认生效）。
    if !roles.has_role(AgentRole::Memory) {
        memory_attempt_notice(spec, true, "没有可用的 memory 角色链");
        return;
    }
    let records = match spec.store.history(&spec.session_id, 30).await {
        Ok(records) => records,
        Err(error) => {
            tracing::warn!(%error, "读取会话历史失败（记忆抽取跳过）");
            memory_attempt_notice(spec, true, &format!("读取会话历史失败: {error}"));
            return;
        }
    };
    let pairs: Vec<(String, String)> = records
        .iter()
        .map(|record| {
            let content = MessageContent::from_json(&record.content_json);
            (record.role.clone(), content.text)
        })
        .collect();
    let transcript = memory::transcript_for_extraction(&pairs, 8_000);
    if transcript.trim().is_empty() {
        memory_attempt_notice(spec, true, "会话历史为空，无可抽取内容");
        return;
    }
    memory_attempt_notice(
        spec,
        false,
        &format!("提交 {} 字符给 memory 角色", transcript.chars().count()),
    );
    let day = wc_core::clock::now_rfc3339();
    let day = day.get(..10).unwrap_or("").to_string();
    match memory::extract_and_store_with_stats(
        &roles,
        store.as_ref(),
        &spec.session_id,
        &day,
        &transcript,
        turns,
    )
    .await
    {
        Ok((summary, stats)) => {
            record_call(spec, &stats, None).await;
            if summary.total_written() > 0
                || summary.session_updated
                || summary.daily_updated
                || summary.duplicates > 0
                || summary.cross_scope_duplicates > 0
            {
                publish(
                    spec,
                    Channel::System,
                    "notice",
                    "memory_manager",
                    json!({
                        "code": "memory.extracted",
                        "text": format!(
                            "记忆抽取：候选 {} / 重复 {} / 跨库重复 {} / 更新 {} / 删除 {}；会话摘要 {}，日摘要 {}",
                            summary.candidates,
                            summary.duplicates,
                            summary.cross_scope_duplicates,
                            summary.updated,
                            summary.deleted,
                            if summary.session_updated { "已更新" } else { "未变" },
                            if summary.daily_updated { "已更新" } else { "未变" },
                        ),
                        "level": "info",
                        "candidates": summary.candidates,
                        "duplicates": summary.duplicates,
                        "cross_scope_duplicates": summary.cross_scope_duplicates,
                        "session_updated": summary.session_updated,
                        "daily_updated": summary.daily_updated,
                    }),
                );
            }
        }
        Err(error) => {
            publish(
                spec,
                Channel::System,
                "notice",
                "memory_manager",
                json!({
                    "code": "memory.extract_failed",
                    "text": format!("记忆抽取失败：{error}"),
                    "level": "warn",
                }),
            );
        }
    }
}
