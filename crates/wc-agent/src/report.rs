//! 运行完成报告的数据模型与确定性生成。
//!
//! 与 `runner::report`（落库/发布）分离：本模块只描述「报告长什么样」，
//! 便于 `MessageContent` 承载 `run_report` 消息、也便于服务端「补生成报告」复用。

use serde::{Deserialize, Serialize};

use crate::board::{BoardTask, ExplorationFact};

/// 完成报告在 `messages.content_json` 中的 kind。
pub const REPORT_CONTENT_KIND: &str = "run_report";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    pub total: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportPlanStats {
    pub total: usize,
    pub done: usize,
    pub failed: usize,
    pub skipped: usize,
    pub in_progress: usize,
    pub failed_nodes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportFact {
    pub kind: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_key: Option<String>,
    pub asset_ids: Vec<String>,
    pub evidence_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportTask {
    pub title: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_node_key: Option<String>,
}

/// 结构化完成报告（同时供服务端「补生成报告」复用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReport {
    pub run_id: String,
    pub outcome: String,
    pub conclusion: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub objective: Option<String>,
    pub turns: usize,
    pub duration_ms: u64,
    pub usage: ReportUsage,
    pub plan: ReportPlanStats,
    pub facts: Vec<ReportFact>,
    pub tasks: Vec<ReportTask>,
    pub evidence_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub suggestions: Vec<String>,
    pub generated_at: String,
    pub regenerated: bool,
}

/// 构建报告所需的确定性输入（全部来自已落库数据）。
pub struct ReportInput {
    pub run_id: String,
    pub outcome: String,
    pub error: Option<String>,
    pub turns: usize,
    pub duration_ms: u64,
    pub usage: ReportUsage,
    pub objective: Option<String>,
    pub tasks: Vec<BoardTask>,
    pub facts: Vec<ExplorationFact>,
    pub evidence_ids: Vec<String>,
    pub generated_at: String,
    pub regenerated: bool,
}

fn clean(text: &str, limit: usize) -> String {
    let scrubbed = wc_core::redact::scrub_secrets(text);
    let trimmed = scrubbed.replace('\n', " ").trim().to_string();
    if trimmed.chars().count() <= limit {
        trimmed
    } else {
        format!("{}…", trimmed.chars().take(limit).collect::<String>())
    }
}

/// 纯函数：由落库数据确定性生成报告（不调用模型）。
pub fn build_run_report(input: ReportInput) -> RunReport {
    let ReportInput {
        run_id,
        outcome,
        error,
        turns,
        duration_ms,
        usage,
        objective,
        tasks,
        facts,
        evidence_ids,
        generated_at,
        regenerated,
    } = input;

    let mut plan = ReportPlanStats {
        total: tasks.len(),
        done: 0,
        failed: 0,
        skipped: 0,
        in_progress: 0,
        failed_nodes: Vec::new(),
    };
    for task in &tasks {
        match task.status.as_str() {
            "done" => plan.done += 1,
            "failed" => {
                plan.failed += 1;
                if let Some(key) = task.plan_node_key.as_deref().filter(|s| !s.is_empty()) {
                    plan.failed_nodes.push(key.to_string());
                }
            }
            "skipped" => plan.skipped += 1,
            _ => plan.in_progress += 1,
        }
    }
    plan.failed_nodes.sort();
    plan.failed_nodes.dedup();

    let error = error.map(|text| clean(&text, 400)).filter(|s| !s.is_empty());
    let conclusion = if outcome == "completed" {
        if plan.total > 0 {
            format!(
                "运行已完成：{} 个任务中 {} 个执行完成、{} 个失败、{} 个跳过；沉淀 {} 条探索事实、{} 份证据。",
                plan.total,
                plan.done,
                plan.failed,
                plan.skipped,
                facts.len(),
                evidence_ids.len()
            )
        } else {
            format!(
                "运行已完成（直接对话路径）：沉淀 {} 条探索事实、{} 份证据。",
                facts.len(),
                evidence_ids.len()
            )
        }
    } else {
        let reason = error.as_deref().unwrap_or("无额外错误详情");
        format!(
            "运行未成功（{outcome}）：{reason}。已完成 {}/{} 个任务，{} 条探索事实、{} 份证据可供排查。",
            plan.done,
            plan.total,
            facts.len(),
            evidence_ids.len()
        )
    };

    let mut suggestions = Vec::new();
    if !plan.failed_nodes.is_empty() {
        suggestions.push(format!(
            "检查失败节点 {} 的通道日志与证据，必要时重试或调整授权范围。",
            plan.failed_nodes.join("、")
        ));
    }
    if outcome != "completed" && error.is_some() {
        suggestions.push("根据上方错误原因调整目标/参数后重新发送任务。".to_string());
    }
    let negative = facts.iter().filter(|fact| fact.kind == "negative").count();
    if negative > 0 {
        suggestions.push(format!(
            "已否定方向 {negative} 条，后续规划应避免重复尝试（见「资产—事实关系图」）。"
        ));
    }
    let findings = facts.iter().filter(|fact| fact.kind == "finding").count();
    if findings > 0 {
        suggestions.push(format!(
            "发现类事实 {findings} 条，可到「审批工作台」复核证据与 POE，并查看「资产—事实关系图」确认覆盖情况。"
        ));
    }
    if suggestions.is_empty() {
        suggestions.push("可在「计划/证据」「任务白板」与「资产—事实关系图」查看完整过程与结果。".to_string());
    }

    let report_facts: Vec<ReportFact> = facts
        .into_iter()
        .take(8)
        .map(|fact| ReportFact {
            kind: fact.kind,
            content: clean(&fact.content, 240),
            node_key: fact.node_key,
            asset_ids: fact.asset_ids,
            evidence_ids: fact.evidence_ids,
        })
        .collect();
    let report_tasks: Vec<ReportTask> = tasks
        .into_iter()
        .take(20)
        .map(|task| ReportTask {
            title: clean(&task.title, 120),
            status: task.status,
            plan_node_key: task.plan_node_key,
        })
        .collect();
    let evidence_ids: Vec<String> = evidence_ids.into_iter().take(12).collect();

    RunReport {
        run_id,
        outcome,
        conclusion,
        objective: objective.map(|text| clean(&text, 200)),
        turns,
        duration_ms,
        usage,
        plan,
        facts: report_facts,
        tasks: report_tasks,
        evidence_ids,
        error,
        suggestions,
        generated_at,
        regenerated,
    }
}

// 报告消息的正文构造见 `crate::messages::MessageContent::report`
// （消息 JSON 形状只有一处定义，避免与服务端各写一份而漂移）。

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_contains_conclusion_stats_facts_and_suggestions() {
        let report = build_run_report(ReportInput {
            run_id: "r1".into(),
            outcome: "failed".into(),
            error: Some("计划执行失败".into()),
            turns: 3,
            duration_ms: 1200,
            usage: ReportUsage { input: 10, output: 20, cache_read: 0, cache_creation: 0, total: 30 },
            objective: Some("扫描 192.0.2.1".into()),
            tasks: vec![BoardTask {
                title: "端口探测".into(),
                status: "failed".into(),
                plan_node_key: Some("T2".into()),
                ..Default::default()
            }],
            facts: vec![ExplorationFact {
                kind: "negative".into(),
                content: "22 端口关闭".into(),
                ..Default::default()
            }],
            evidence_ids: vec!["ev_1".into()],
            generated_at: "2026-01-01T00:00:00Z".into(),
            regenerated: false,
        });
        assert!(report.conclusion.contains("failed"));
        assert_eq!(report.plan.failed_nodes, vec!["T2"]);
        assert_eq!(report.facts.len(), 1);
        assert_eq!(report.evidence_ids, vec!["ev_1"]);
        assert!(report.suggestions.iter().any(|s| s.contains("T2")));
        assert!(report.suggestions.iter().any(|s| s.contains("已否定方向")));
    }
}
