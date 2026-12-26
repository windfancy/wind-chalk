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
    // 方案 B：抽取输入改结构化事实 + 结论 + 授权范围；裸对话文本不再进 L3 经验抽取。
    let facts = spec
        .store
        .board_list_facts(&spec.root_session_id)
        .await
        .unwrap_or_default();
    let tasks = spec
        .store
        .board_list_tasks(&spec.root_session_id)
        .await
        .unwrap_or_default();
    let mut pairs: Vec<(String, String)> = Vec::new();
    pairs.push((
        "scope".to_string(),
        if spec.memory_scope_key.is_empty() {
            "通用（未绑定资产组）".to_string()
        } else {
            format!("授权范围 {}（隔离={}）", spec.memory_scope_key, spec.memory_scope_isolated)
        },
    ));
    let completed: Vec<String> = tasks
        .iter()
        .filter(|task| task.status == "done")
        .filter_map(|task| {
            let summary = task.result_summary.as_deref().unwrap_or("").trim();
            (!summary.is_empty()).then(|| format!("{}：{}", task.title, summary))
        })
        .take(12)
        .collect();
    for line in &completed {
        pairs.push(("conclusion".to_string(), line.clone()));
    }
    let fact_lines: Vec<String> = facts
        .iter()
        .map(|fact| {
            let mut line = format!("[{} {}] {}", fact.kind, fact.fact_type, fact.content);
            if let Some(node) = fact.node_key.as_deref() {
                line.push_str(&format!("（节点 {node}）"));
            }
            if !fact.asset_ids.is_empty() {
                line.push_str(&format!(" 资产 {}", fact.asset_ids.join(",")));
            }
            if !fact.evidence_ids.is_empty() {
                line.push_str(&format!(" 证据 {}", fact.evidence_ids.join(",")));
            }
            line
        })
        .take(20)
        .collect();
    for line in fact_lines {
        pairs.push(("fact".to_string(), line));
    }
    // 无结构化事实/结论时，用最近的用户目标与运行结论补充上下文（仍不喂裸对话流水）。
    if completed.is_empty()
        && facts.is_empty()
        && let Ok(records) = spec.store.history(&spec.session_id, 10).await
    {
        for record in records.iter().rev().find(|r| r.role == "user").into_iter() {
            let content = MessageContent::from_json(&record.content_json);
            if !content.text.trim().is_empty() {
                pairs.push(("goal".to_string(), content.text));
                break;
            }
        }
    }
    let transcript =
        memory::transcript_for_extraction(&pairs, memory::EXTRACTION_TRANSCRIPT_MAX_CHARS);
    if transcript.trim().is_empty() {
        memory_attempt_notice(spec, true, "没有可抽取的结构化事实或结论");
        return;
    }
    memory_attempt_notice(
        spec,
        false,
        &format!("提交 {} 字符结构化事实给 memory 角色", transcript.chars().count()),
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
        &spec.memory_scope_key,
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
                || summary.skipped > 0
            {
                publish(
                    spec,
                    Channel::System,
                    "notice",
                    "memory_manager",
                    json!({
                        "code": "memory.extracted",
                        "text": format!(
                            "记忆抽取：候选 {} / 重复 {} / 跨库重复 {} / 更新 {} / 删除 {} / 跳过 {}；会话摘要 {}，日摘要 {}",
                            summary.candidates,
                            summary.duplicates,
                            summary.cross_scope_duplicates,
                            summary.updated,
                            summary.deleted,
                            summary.skipped,
                            if summary.session_updated { "已更新" } else { "未变" },
                            if summary.daily_updated { "已更新" } else { "未变" },
                        ),
                        "level": "info",
                        "candidates": summary.candidates,
                        "duplicates": summary.duplicates,
                        "cross_scope_duplicates": summary.cross_scope_duplicates,
                        "skipped": summary.skipped,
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
