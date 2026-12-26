/* 计划与证据视图（M3）：节点执行状态/耗时/结果摘要与失败原因、资产锚点、事实血缘、覆盖度、证据与导出。 */

import { api } from "../api.js";
import { buildSessionGraph, createRelationGraph } from "./relation_graph.js";

const STATUS_LABELS = {
  pending: "待执行",
  ready: "可执行",
  running: "运行中",
  done: "完成",
  failed: "失败",
  skipped: "跳过",
};

const FACT_KIND_LABELS = {
  fact: "已确认",
  negative: "已否定",
  finding: "发现",
};

function intentText(intentJson) {
  if (!intentJson) {
    return null;
  }
  try {
    const intent = JSON.parse(intentJson);
    const parts = [];
    if (intent.hypothesis) parts.push(`假设：${intent.hypothesis}`);
    if (intent.vuln_class) parts.push(`类别：${intent.vuln_class}`);
    if (intent.verify_method) parts.push(`验证：${intent.verify_method}`);
    if (intent.evidence_required) parts.push(`证据：${intent.evidence_required}`);
    if (intent.severity) parts.push(`严重度：${intent.severity}`);
    return parts.length ? parts.join("；") : null;
  } catch {
    return intentJson;
  }
}

export function mountPlan(root, options) {
  const sessionId = options.sessionId;
  root.textContent = "";
  const container = document.createElement("div");
  container.className = "settings";

  const head = document.createElement("section");
  head.className = "card";
  const title = document.createElement("h3");
  title.textContent = "计划与证据";
  const actions = document.createElement("div");
  actions.className = "form-actions";
  const refresh = document.createElement("button");
  refresh.textContent = "刷新";
  const exportButton = document.createElement("button");
  exportButton.className = "primary";
  exportButton.textContent = "导出归档 zip";
  const back = document.createElement("a");
  back.href = `#/chat/${encodeURIComponent(sessionId)}`;
  back.textContent = "← 回到会话";
  const assetsLink = document.createElement("a");
  assetsLink.href = "#/assets";
  assetsLink.textContent = "资产管理";
  const hint = document.createElement("span");
  hint.className = "hint";
  actions.append(refresh, exportButton, back, assetsLink, hint);
  head.append(title, actions);

  const planCard = document.createElement("section");
  planCard.className = "card";
  const planTitle = document.createElement("h3");
  planTitle.textContent = "计划";
  const planBox = document.createElement("div");
  planCard.append(planTitle, planBox);

  const factCard = document.createElement("section");
  factCard.className = "card";
  const factTitle = document.createElement("h3");
  factTitle.textContent = "事实、血缘与锚点";
  const factBox = document.createElement("div");
  factCard.append(factTitle, factBox);

  const coverageCard = document.createElement("section");
  coverageCard.className = "card";
  const coverageTitle = document.createElement("h3");
  coverageTitle.textContent = "资产覆盖视图";
  const coverageBox = document.createElement("div");
  coverageCard.append(coverageTitle, coverageBox);

  const relationGraph = createRelationGraph();

  const evidenceCard = document.createElement("section");
  evidenceCard.className = "card";
  const evidenceTitle = document.createElement("h3");
  evidenceTitle.textContent = "证据";
  const evidenceBox = document.createElement("div");
  evidenceCard.append(evidenceTitle, evidenceBox);

  container.append(head, planCard, relationGraph.element, factCard, coverageCard, evidenceCard);
  root.append(container);

  function durationText(startedAt, finishedAt) {
    if (!startedAt) return null;
    const start = Date.parse(startedAt);
    if (Number.isNaN(start)) return null;
    const end = finishedAt ? Date.parse(finishedAt) : Date.now();
    if (Number.isNaN(end)) return null;
    const seconds = Math.max(0, Math.round((end - start) / 1000));
    if (seconds < 60) return `${seconds}s`;
    const minutes = Math.floor(seconds / 60);
    return `${minutes}m${seconds % 60}s`;
  }

  function renderPlan(plan, exploration) {
    planBox.textContent = "";
    if (!plan) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = "这个会话还没有计划（需要绑定 planner 角色并打开 planning.enabled）。";
      planBox.append(empty);
      return;
    }
    const objective = document.createElement("p");
    objective.textContent = `目标：${plan.objective} · 状态：${plan.status} · revision ${plan.revision}`;
    objective.style.whiteSpace = "pre-wrap";
    planBox.append(objective);
    if (plan.analysis) {
      const analysisTitle = document.createElement("div");
      analysisTitle.className = "hint";
      analysisTitle.textContent = "规划分析";
      const analysis = document.createElement("p");
      analysis.className = "plan-detail";
      analysis.style.margin = "4px 0 10px";
      analysis.textContent = String(plan.analysis);
      planBox.append(analysisTitle, analysis);
    }
    const factsByNode = new Map();
    for (const fact of exploration?.facts ?? []) {
      if (!fact.node_key) continue;
      if (!factsByNode.has(fact.node_key)) factsByNode.set(fact.node_key, []);
      factsByNode.get(fact.node_key).push(fact);
    }
    const nodesTitle = document.createElement("div");
    nodesTitle.className = "hint";
    nodesTitle.textContent = `计划节点（${plan.nodes?.length ?? 0}）`;
    planBox.append(nodesTitle);
    for (const node of plan.nodes ?? []) {
      const row = document.createElement("div");
      row.className = "profile-row";
      const name = document.createElement("span");
      name.className = "name";
      name.textContent = node.node_key;
      const status = document.createElement("span");
      status.className = `badge ${node.status === "done" ? "ok" : node.status === "failed" ? "failed" : node.status === "running" ? "running" : ""}`;
      status.textContent = STATUS_LABELS[node.status] ?? node.status;
      const detail = document.createElement("span");
      detail.className = "rule-detail plan-detail";
      const parts = [node.title, `尝试 ${node.attempts ?? 0}`];
      const duration = durationText(node.started_at, node.finished_at);
      if (duration) {
        parts.push(`耗时 ${duration}`);
      } else if (node.started_at) {
        parts.push(`开始 ${node.started_at}`);
      }
      if (node.finished_at) parts.push(`结束 ${node.finished_at}`);
      if (node.depends_on?.length) {
        parts.push(`依赖 ${node.depends_on.join(",")}`);
      }
      if (node.tool_hint) parts.push(`工具提示 ${node.tool_hint}`);
      const intent = intentText(node.intent_json);
      if (intent) {
        parts.push(`意图：${intent}`);
      }
      if (node.asset_ids?.length) {
        parts.push(`锚定资产 ${node.asset_ids.join(",")}`);
      }
      const nodeFacts = factsByNode.get(node.node_key) ?? [];
      if (nodeFacts.length) {
        const latest = nodeFacts[nodeFacts.length - 1];
        const text = String(latest.content ?? "").replace(/\s+/g, " ").trim();
        parts.push(`${node.status === "failed" ? "失败/结果摘要" : "结果摘要"}：${text.length > 220 ? `${text.slice(0, 220)}…` : text}`);
      }
      detail.textContent = parts.join(" · ");
      row.append(name, status, detail);
      planBox.append(row);
    }
  }

  function renderFacts(exploration) {
    factBox.textContent = "";
    const facts = exploration?.facts ?? [];
    const edges = exploration?.edges ?? [];
    const anchors = exploration?.anchors ?? [];
    if (!facts.length && !edges.length) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent =
        "还没有探索事实（节点终态会自动沉淀结果事实；模型可用 record_fact 追加已确认/已否定情报）。";
      factBox.append(empty);
      return;
    }
    const summary = document.createElement("p");
    summary.textContent = `事实 ${facts.length} 条 · 血缘边 ${edges.length} 条 · 资产锚点 ${anchors.length} 个`;
    factBox.append(summary);
    for (const fact of facts) {
      const row = document.createElement("div");
      row.className = "profile-row";
      const name = document.createElement("span");
      name.className = "name";
      name.textContent = fact.id;
      const badge = document.createElement("span");
      badge.className = `badge ${fact.kind === "fact" || fact.kind === "finding" ? "ok" : ""}`;
      badge.textContent = FACT_KIND_LABELS[fact.kind] ?? fact.kind;
      const detail = document.createElement("span");
      detail.className = "rule-detail plan-detail";
      const parts = [fact.content];
      if (fact.node_key) parts.push(`节点 ${fact.node_key}`);
      if (fact.asset_ids?.length) parts.push(`资产 ${fact.asset_ids.join(",")}`);
      if (fact.evidence_ids?.length) parts.push(`证据 ${fact.evidence_ids.join(",")}`);
      detail.textContent = parts.join(" · ");
      row.append(name, badge, detail);
      factBox.append(row);
    }
    if (edges.length) {
      const lineageTitle = document.createElement("p");
      lineageTitle.textContent = "血缘关系";
      factBox.append(lineageTitle);
      for (const edge of edges.slice(0, 60)) {
        const line = document.createElement("div");
        line.className = "profile-row";
        const name = document.createElement("span");
        name.className = "name";
        name.textContent = `${edge.src_type}:${edge.src_id}`;
        const rel = document.createElement("span");
        rel.className = "badge";
        rel.textContent = edge.rel;
        const detail = document.createElement("span");
        detail.className = "rule-detail plan-detail";
        detail.textContent = `→ ${edge.dst_type}:${edge.dst_id}`;
        line.append(name, rel, detail);
        factBox.append(line);
      }
    }
  }

  function renderCoverage(exploration) {
    coverageBox.textContent = "";
    const coverage = exploration?.coverage;
    const assets = coverage?.assets ?? [];
    if (!assets.length) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent =
        "还没有授权资产：在会话头「资产组」绑定资产组（资产与资产组在「资产管理」页维护），或用 asset_upsert 登记目标资产后按锚点统计覆盖度。";
      coverageBox.append(empty);
      return;
    }
    const summary = document.createElement("p");
    summary.textContent = `覆盖 ${coverage.covered}/${coverage.assets_total}（${Math.round(coverage.coverage_percent ?? 0)}%）· 未覆盖 ${coverage.uncovered}`;
    coverageBox.append(summary);
    for (const asset of assets) {
      const row = document.createElement("div");
      row.className = "profile-row";
      const name = document.createElement("span");
      name.className = "name";
      name.textContent = `${asset.kind} · ${asset.value}`;
      const badge = document.createElement("span");
      badge.className = `badge ${asset.covered ? "ok" : "failed"}`;
      badge.textContent = asset.covered ? "已覆盖" : "未覆盖";
      const detail = document.createElement("span");
      detail.className = "rule-detail plan-detail";
      const parts = [];
      if (asset.tested_by?.length) {
        parts.push(`被测节点 ${asset.tested_by.join(",")}`);
      } else {
        parts.push("无锚定节点");
      }
      parts.push(`事实 ${asset.facts_count ?? 0}（否定 ${asset.negative_count ?? 0}）`);
      parts.push(`发现 ${asset.findings_count ?? 0}`);
      if (asset.traffic) parts.push("有流量");
      if (asset.evidence) parts.push("有证据");
      detail.textContent = parts.join(" · ");
      row.append(name, badge, detail);
      coverageBox.append(row);
    }
  }

  function renderEvidence(evidence) {
    evidenceBox.textContent = "";
    if (!evidence?.length) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = "还没有证据（工具输出/产物会写进证据库）。";
      evidenceBox.append(empty);
      return;
    }
    for (const row of evidence) {
      const line = document.createElement("div");
      line.className = "profile-row";
      const name = document.createElement("span");
      name.className = "name";
      name.textContent = row.id;
      const kind = document.createElement("span");
      kind.className = "badge";
      kind.textContent = row.kind;
      const detail = document.createElement("span");
      detail.className = "rule-detail plan-detail";
      detail.textContent = `${row.sha256.slice(0, 12)}… · ${row.bytes} 字节${row.mime ? ` · ${row.mime}` : ""}${row.run_id ? ` · 运行 ${row.run_id}` : ""}`;
      const view = document.createElement("a");
      view.href = `/api/evidence/${encodeURIComponent(row.id)}/raw`;
      view.target = "_blank";
      view.rel = "noopener";
      view.textContent = "查看原文";
      const highlight = options.highlightEvidence === row.id;
      if (highlight) {
        line.classList.add("active");
      }
      line.append(name, kind, detail, view);
      evidenceBox.append(line);
    }
    if (options.highlightEvidence) {
      const target = evidenceBox.querySelector(".profile-row.active");
      target?.scrollIntoView({ block: "center" });
    }
  }

  async function load() {
    try {
      const [planPayload, evidencePayload, explorationPayload, boardPayload] = await Promise.all([
        api.sessionPlan(sessionId),
        api.sessionEvidence(sessionId),
        api.sessionExploration(sessionId),
        api.board(sessionId).catch(() => null),
      ]);
      renderPlan(planPayload.plan, explorationPayload);
      relationGraph.render(buildSessionGraph(explorationPayload, planPayload, boardPayload, sessionId));
      renderFacts(explorationPayload);
      renderCoverage(explorationPayload);
      renderEvidence(evidencePayload.evidence);
      hint.textContent = `压缩记录 ${planPayload.compactions?.length ?? 0} 条 · 事实 ${explorationPayload.facts?.length ?? 0} 条`;
    } catch (error) {
      hint.textContent = `加载失败：${error.message}`;
    }
  }

  refresh.addEventListener("click", () => load());

  exportButton.addEventListener("click", async () => {
    try {
      hint.textContent = "正在打包…";
      const blob = await api.exportSession(sessionId);
      const url = URL.createObjectURL(blob);
      const link = document.createElement("a");
      link.href = url;
      link.download = `${sessionId}.zip`;
      document.body.append(link);
      link.click();
      link.remove();
      URL.revokeObjectURL(url);
      hint.textContent = "已下载导出包";
    } catch (error) {
      hint.textContent = `导出失败：${error.message}`;
    }
  });

  load();
  return () => {};
}
