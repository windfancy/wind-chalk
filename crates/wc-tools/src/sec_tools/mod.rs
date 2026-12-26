//! 专业安全测试工具集（L0–P3，按阶段落地）。

pub mod core;
pub mod graph;
pub mod p1;
pub mod p1_findings;
pub mod p2;
pub mod p2_coverage;
pub mod p2_traffic;
pub mod p3;
pub mod p3_report;
pub mod p4_basic;
pub mod p5_web;
pub mod pty;

use std::sync::Arc;

use crate::registry::Tool;

/// 安全测试工具全集（P0.2 基础 13 个 + P1/P2/P3/P4；`delegate_task`/`steer_task` 由既有子代理工具覆盖，
/// `dedup_guard` 由既有 LoopDetector 覆盖，`rate_policy` 在 Gate 层实现）。
pub fn all_tools() -> Vec<Arc<dyn Tool>> {
    let mut tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(core::HttpFetchTool),
        Arc::new(core::ScopeListTool),
        Arc::new(core::ScopeAddTool),
        Arc::new(core::EvidenceGetTool),
        Arc::new(core::EvidenceSearchTool),
        Arc::new(core::AssetUpsertTool),
        Arc::new(core::AssetQueryTool),
        Arc::new(core::TaskOverviewTool),
    ];
    tools.extend(pty::all_pty_tools());
    tools.extend(p1::all_p1_tools());
    tools.extend(p1_findings::all_p1_finding_tools());
    tools.extend(p2::all_p2_tools());
    tools.extend(p2_traffic::all_p2_traffic_tools());
    tools.extend(p2_coverage::all_p2_coverage_tools());
    tools.extend(p3::all_p3_tools());
    tools.extend(p3_report::all_p3_report_tools());
    tools.extend(p4_basic::all_p4_tools());
    tools.extend(p5_web::all_p5_tools());
    tools.extend(graph::all_graph_tools());
    tools
}
