/* 计划与证据视图（M3）：节点状态/验收/judge 结论、证据列表与原文、导出归档。 */

import { api } from "../api.js";

const STATUS_LABELS = {
  pending: "待执行",
  ready: "可执行",
  running: "运行中",
  done: "完成",
  failed: "失败",
  skipped: "跳过",
};

function acceptanceText(acceptanceJson) {
  if (!acceptanceJson) {
    return "（无验收）";
  }
  try {
    const acceptance = JSON.parse(acceptanceJson);
    if (acceptance.kind === "command") {
      const expect = acceptance.expect_exit ?? 0;
      const stdout = acceptance.stdout_contains ? ` 且输出含 ${acceptance.stdout_contains}` : "";
      return `命令退出码 ${expect}${stdout}：${acceptance.command}`;
    }
    if (acceptance.kind === "artifact") {
      const min = acceptance.min_bytes ? `（≥ ${acceptance.min_bytes} 字节）` : "";
      return `产物存在${min}：${acceptance.path}`;
    }
    if (acceptance.kind === "manual") {
      return "人工/judge 语义判定";
    }
    return "待后续节点或人工";
  } catch {
    return acceptanceJson;
  }
}

function verdictSummary(verdictJson) {
  if (!verdictJson) {
    return null;
  }
  try {
    const verdict = JSON.parse(verdictJson);
    const refs = (verdict.evidence_refs ?? []).map((id) => `[${id}]`).join(" ");
    const flag = verdict.passed ? "通过" : verdict.verified ? "未通过" : "未验证";
    return `${flag}（${verdict.source}）${verdict.reason ?? ""} ${refs}`.trim();
  } catch {
    return verdictJson;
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
  const hint = document.createElement("span");
  hint.className = "hint";
  actions.append(refresh, exportButton, back, hint);
  head.append(title, actions);

  const planCard = document.createElement("section");
  planCard.className = "card";
  const planTitle = document.createElement("h3");
  planTitle.textContent = "计划";
  const planBox = document.createElement("div");
  planCard.append(planTitle, planBox);

  const evalCard = document.createElement("section");
  evalCard.className = "card";
  const evalTitle = document.createElement("h3");
  evalTitle.textContent = "验收记录";
  const evalBox = document.createElement("div");
  evalCard.append(evalTitle, evalBox);

  const evidenceCard = document.createElement("section");
  evidenceCard.className = "card";
  const evidenceTitle = document.createElement("h3");
  evidenceTitle.textContent = "证据";
  const evidenceBox = document.createElement("div");
  evidenceCard.append(evidenceTitle, evidenceBox);

  container.append(head, planCard, evalCard, evidenceCard);
  root.append(container);

  function renderPlan(plan) {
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
    planBox.append(objective);
    for (const node of plan.nodes) {
      const row = document.createElement("div");
      row.className = "profile-row";
      const name = document.createElement("span");
      name.className = "name";
      name.textContent = `${node.node_key} · ${node.kind}`;
      const status = document.createElement("span");
      status.className = `badge ${node.status === "done" ? "ok" : node.status === "failed" ? "failed" : node.status === "running" ? "running" : ""}`;
      status.textContent = STATUS_LABELS[node.status] ?? node.status;
      const detail = document.createElement("span");
      detail.className = "tag";
      const parts = [
        node.title,
        acceptanceText(node.acceptance_json),
        `尝试 ${node.attempts}`,
      ];
      if (node.depends_on?.length) {
        parts.push(`依赖 ${node.depends_on.join(",")}`);
      }
      const verdict = verdictSummary(node.verdict_json);
      if (verdict) {
        parts.push(`判定：${verdict}`);
      }
      detail.textContent = parts.join(" · ");
      row.append(name, status, detail);
      planBox.append(row);
    }
  }

  function renderEvaluations(evaluations) {
    evalBox.textContent = "";
    if (!evaluations?.length) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = "还没有验收记录。";
      evalBox.append(empty);
      return;
    }
    for (const row of evaluations) {
      const line = document.createElement("div");
      line.className = "profile-row";
      const name = document.createElement("span");
      name.className = "name";
      name.textContent = row.task_id ?? row.criterion_id ?? "-";
      const badge = document.createElement("span");
      badge.className = `badge ${row.passed ? "ok" : "failed"}`;
      badge.textContent = row.passed ? "通过" : "未通过";
      const detail = document.createElement("span");
      detail.className = "tag";
      detail.textContent = `${row.source} · ${row.reason ?? ""} · 证据 ${(row.evidence_refs ?? []).join(",") || "无"}`;
      line.append(name, badge, detail);
      evalBox.append(line);
    }
  }

  function renderEvidence(evidence) {
    evidenceBox.textContent = "";
    if (!evidence?.length) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = "还没有证据（验收命令/产物会写进证据库）。";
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
      detail.className = "tag";
      detail.textContent = `${row.sha256.slice(0, 12)}… · ${row.bytes} 字节 · 引用 ${row.ref_count}`;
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
      const [planPayload, evidencePayload] = await Promise.all([
        api.sessionPlan(sessionId),
        api.sessionEvidence(sessionId),
      ]);
      renderPlan(planPayload.plan);
      renderEvaluations(planPayload.evaluations);
      renderEvidence(evidencePayload.evidence);
      hint.textContent = `压缩记录 ${planPayload.compactions?.length ?? 0} 条`;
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
