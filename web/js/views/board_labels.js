/* 任务白板共享常量：角色/状态/情报类型标签（从 board.js 拆出）。 */

export const ROLE_LABELS = {
  planner: "规划器",
  executor: "执行器",
  judge: "验收器",
  compactor: "压缩器",
  memory: "记忆",
  digest: "消化器",
  worker: "工人",
};

export const COLUMNS = [
  { key: "pending", title: "待下发", statuses: ["pending"] },
  { key: "active", title: "进行中", statuses: ["dispatched", "in_progress"] },
  { key: "review", title: "待验收", statuses: ["review"] },
  { key: "done", title: "已验收", statuses: ["done"] },
  { key: "failed", title: "驳回 / 失败", statuses: ["rejected", "failed"] },
];

export const STATUS_LABELS = {
  pending: "待下发",
  dispatched: "已下发",
  in_progress: "进行中",
  review: "待验收",
  done: "验收通过",
  rejected: "已驳回",
  failed: "失败",
};

export const FINDING_KIND_LABELS = {
  result_summary: "执行器结果概要",
  document: "文档摘要/路径",
  execution_error: "执行错误",
  verification: "验证器验证结果",
  problem: "存在问题",
  insight: "发现",
  risk: "风险",
  decision: "决策",
  fact: "事实",
};

// 0.1.1 A6/A7：数据共享（只读看板）只放事实与证据；过程流水（verification/problem/
// document/execution_error/result_summary）走通道事件，不在此显示也不接受审核。
export const INTELLIGENCE_KINDS = ["insight", "risk", "decision", "fact"];

export const FINDING_KINDS = [
  ["insight", "发现"],
  ["risk", "风险"],
  ["decision", "决策"],
  ["fact", "事实"],
];

export function roleLabel(role) {
  return ROLE_LABELS[role] ?? role;
}
