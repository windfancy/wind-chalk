/* 任务白板 · 任务区（从 board.js 拆出）：添加任务表单、看板列、数据共享（只读看板）。
 * `createTaskPanels({ state, refresh, attachTask })` 返回
 * `{ elements, notice, grid, renderTasks(board), renderFindings(board) }`。 */

import { api } from "../api.js";
import { describeError, el, formatDateTime, showNotice } from "./ui.js";
import {
  COLUMNS,
  FINDING_KINDS,
  FINDING_KIND_LABELS,
  INTELLIGENCE_KINDS,
  STATUS_LABELS,
} from "./board_labels.js";

export function createTaskPanels({ state, refresh, attachTask }) {
  // ---------------- 添加任务 ----------------
  const addCard = el("section", "card");
  addCard.append(el("h3", null, "添加任务（下发到白板）"));
  const addForm = el("form", "form-grid");
  const titleField = el("label", "field");
  const titleInput = document.createElement("input");
  titleInput.type = "text";
  titleInput.placeholder = "任务标题（动词开头）";
  titleField.append(el("span", null, "标题 *"), titleInput);
  const descField = el("label", "field");
  const descInput = document.createElement("input");
  descInput.type = "text";
  descInput.placeholder = "任务说明（可选）";
  descField.append(el("span", null, "说明"), descInput);
  const acceptanceField = el("label", "field");
  const acceptanceInput = document.createElement("input");
  acceptanceInput.type = "text";
  acceptanceInput.placeholder = "完成标准（可验证，如：out.txt 存在且含结论）";
  acceptanceField.append(el("span", null, "完成标准"), acceptanceInput);
  const ownerField = el("label", "field");
  const ownerInput = document.createElement("input");
  ownerInput.type = "text";
  ownerInput.placeholder = "负责人（executor / user…）";
  ownerInput.value = "executor";
  ownerField.append(el("span", null, "负责人"), ownerInput);
  const addActions = el("div", "form-actions");
  const addButton = el("button", "primary", "＋ 添加任务");
  addButton.type = "submit";
  addActions.append(addButton);
  addForm.append(titleField, descField, acceptanceField, ownerField, addActions);
  const addNotice = el("div");
  addCard.append(addForm, addNotice);

  // ---------------- 任务胶囊墙 ----------------
  const boardCard = el("section", "card");
  boardCard.append(el("h3", null, "任务白板"));
  const boardNotice = el("div");
  const boardGrid = el("div", "board-capsule-wall");
  boardCard.append(boardNotice, boardGrid);

  // ---------------- 数据共享（只读看板） ----------------
  const findingCard = el("section", "card");
  findingCard.append(el("h3", null, "数据共享（只读看板）"));
  findingCard.append(
    el(
      "p",
      "hint",
      "只读看板：展示共享的探索事实（已确认 / 已否定 / 发现）与关键情报，供所有智能体与用户查阅；审核 / POE / 重测在「审批工作台」。",
    ),
  );
  const coverageRow = el("div", "form-actions");
  const coverageLine = el("span", "hint", "");
  const coverageLink = document.createElement("a");
  coverageLink.textContent = "查看事实血缘与资产覆盖视图 →";
  const assetsLink = document.createElement("a");
  assetsLink.textContent = "资产管理 →";
  assetsLink.href = "#/";
  coverageRow.append(coverageLine, coverageLink, assetsLink);
  const factHeading = el(
    "div",
    "hint",
    "探索事实（节点终态自动沉淀结果；模型可用 record_fact 追加已确认/已否定情报；finding_record 与人工共享也会入图）",
  );
  const factList = el("div", "rule-list");
  const findingHeading = el("div", "hint", "关键情报共享（人工 / board_finding_add / finding_record）");
  const findingList = el("div", "rule-list");
  const findingForm = el("form", "form-grid");
  const kindField = el("label", "field");
  const kindSelect = document.createElement("select");
  for (const [value, label] of FINDING_KINDS) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = `${label}（${value}）`;
    kindSelect.append(option);
  }
  kindField.append(el("span", null, "类型"), kindSelect);
  const contentField = el("label", "field wide");
  const contentInput = document.createElement("input");
  contentInput.type = "text";
  contentInput.placeholder = "共享数据内容（事实 / 发现 / 风险 / 决策；智能体也可通过 board_finding_add 写入）";
  contentField.append(el("span", null, "内容 *"), contentInput);
  const assetField = el("label", "field wide");
  const assetSelect = document.createElement("select");
  assetSelect.multiple = true;
  assetSelect.size = 3;
  assetField.append(el("span", null, "锚定资产（可多选；不选则只入共享情报）"), assetSelect);
  const findingActions = el("div", "form-actions");
  const findingButton = el("button", "primary", "共享情报");
  findingButton.type = "submit";
  findingActions.append(findingButton);
  findingForm.append(kindField, contentField, assetField, findingActions);
  const findingNotice = el("div");
  findingCard.append(
    coverageRow,
    factHeading,
    factList,
    findingHeading,
    findingList,
    findingForm,
    findingNotice,
  );

  const FACT_KIND_LABELS = {
    fact: "已确认",
    negative: "已否定",
    finding: "发现",
  };

  function taskAction(task, status, label, className = "", backdrop = null) {
    const button = el("button", className, label);
    button.type = "button";
    button.addEventListener("click", async () => {
      try {
        await api.updateTask(task.id, { status });
        if (backdrop) backdrop.remove();
        showNotice(boardNotice, "ok", `任务「${task.title}」已更新为 ${STATUS_LABELS[status] ?? status}`);
        await refresh();
      } catch (error) {
        showNotice(boardNotice, "bad", describeError(error));
      }
    });
    return button;
  }

  function openTaskDetail(task) {
    const backdrop = el("div", "modal-backdrop");
    const modal = el("div", "modal");
    const head = el("div", "modal-head");
    head.append(el("h3", null, `任务：${task.title}`));
    const close = el("button", null, "关闭");
    close.type = "button";
    head.append(close);
    modal.append(head);
    const meta = [
      `状态：${STATUS_LABELS[task.status] ?? task.status}`,
      task.plan_node_key ? `计划节点：${task.plan_node_key}` : null,
      task.owner ? `负责人：${task.owner}` : null,
      task.id ? `任务 id：${task.id}` : null,
      task.run_id ? `运行：${task.run_id}` : null,
      task.updated_at ? `更新 ${formatDateTime(task.updated_at)}` : null,
    ]
      .filter(Boolean)
      .join(" · ");
    modal.append(el("div", "hint", meta));
    if (task.description) modal.append(el("div", "task-desc", `说明：${task.description}`));
    if (task.acceptance) modal.append(el("div", "task-acceptance", `完成标准：${task.acceptance}`));
    if (task.result_summary) modal.append(el("div", "task-summary", `结果概要：${task.result_summary}`));
    if (task.review_note) modal.append(el("div", "task-review", `备注：${task.review_note}`));

    const actions = el("div", "task-actions");
    if (task.status === "pending") actions.append(taskAction(task, "dispatched", "下发", "primary", backdrop));
    if (task.status === "dispatched") actions.append(taskAction(task, "in_progress", "开始", "primary", backdrop));
    if (task.status === "failed") actions.append(taskAction(task, "in_progress", "重新开始", "primary", backdrop));
    const spawnSub = el("button", null, "派生子代理");
    spawnSub.type = "button";
    spawnSub.addEventListener("click", () => {
      backdrop.remove();
      attachTask(task);
    });
    actions.append(spawnSub);
    const remove = el("button", "danger", "删除");
    remove.type = "button";
    remove.addEventListener("click", async () => {
      try {
        await api.deleteTask(task.id);
        backdrop.remove();
        showNotice(boardNotice, "ok", `已删除任务「${task.title}」`);
        await refresh();
      } catch (error) {
        showNotice(boardNotice, "bad", describeError(error));
      }
    });
    actions.append(remove);
    modal.append(actions);
    backdrop.append(modal);
    document.body.append(backdrop);
    close.addEventListener("click", () => backdrop.remove());
    backdrop.addEventListener("click", (event) => {
      if (event.target === backdrop) backdrop.remove();
    });
  }

  function renderTasks(board) {
    boardGrid.textContent = "";
    const tasks = board.tasks ?? [];
    if (tasks.length === 0) {
      // 无计划任务往往不是渲染失败，而是该会话未规划/规划失败退回直接执行；明确说明。
      const empty = el(
        "div",
        "hint",
        "该会话没有计划任务：未启用规划，或规划阶段失败后已退回无计划直接执行（可在会话消息或数据共享里查看实际产出）。",
      );
      boardGrid.append(empty);
      return;
    }
    for (const column of COLUMNS) {
      const items = tasks.filter((task) => column.statuses.includes(task.status));
      const group = el("div", "board-capsule-group");
      const colHead = el("div", "board-col-head");
      colHead.append(el("strong", null, column.title), el("span", "badge", String(items.length)));
      group.append(colHead);
      if (items.length === 0) {
        group.append(el("div", "hint", "（空）"));
      }
      const list = el("div", "board-capsule-list");
      for (const task of items) {
        const capsule = el("div", `task-capsule status-${task.status}`);
        const top = el("div", "task-capsule-head");
        top.append(el("span", `badge status-badge-${task.status}`, STATUS_LABELS[task.status] ?? task.status));
        top.append(el("strong", null, task.title));
        if (task.plan_node_key) top.append(el("span", "tag", task.plan_node_key));
        const detail = el("button", "capsule-detail", "详情");
        detail.type = "button";
        detail.addEventListener("click", () => openTaskDetail(task));
        top.append(detail);
        capsule.append(top);
        const meta = [task.owner ? `负责人：${task.owner}` : null, task.updated_at ? `更新 ${formatDateTime(task.updated_at)}` : null]
          .filter(Boolean)
          .join(" · ");
        if (meta) capsule.append(el("div", "hint", meta));
        list.append(capsule);
      }
      if (items.length > 0) group.append(list);
      boardGrid.append(group);
    }
  }

// 证据详情块：显示证据 ID、SHA256、物理路径与「查看原文」入口。
function appendEvidenceDetails(parent, item) {
  const details = Array.isArray(item.evidence) ? item.evidence : [];
  const ids = Array.isArray(item.evidence_ids) ? item.evidence_ids : [];
  if (details.length === 0 && ids.length === 0) return;
  const box = el("div", "evidence-list");
  box.style.display = "flex";
  box.style.flexDirection = "column";
  box.style.gap = "4px";
  const list = details.length > 0
    ? details
    : ids.map((id) => ({ id, missing: true }));
  for (const evidence of list) {
    const line = el("div", "evidence-detail");
    if (evidence.missing) {
      line.textContent = `证据 ${evidence.id} ·（详情缺失或未登记）`;
      const link = el("a", "evidence-chip", "查看原文");
      link.href = evidence.raw_url || `/api/evidence/${encodeURIComponent(evidence.id)}/raw`;
      link.target = "_blank";
      link.rel = "noopener";
      box.append(line, link);
      continue;
    }
    line.textContent = `证据 ${evidence.id} · ${evidence.kind || "evidence"} · ${evidence.bytes ?? "?"} 字节 · sha256 ${evidence.sha256} · 物理路径 ${evidence.physical_path}`;
    const link = el("a", "evidence-chip", "查看原文");
    link.href = evidence.raw_url;
    link.target = "_blank";
    link.rel = "noopener";
    link.title = evidence.physical_path || "";
    const row = el("div", "composer-actions");
    row.append(line, link);
    box.append(row);
  }
  parent.append(box);
}

  function renderFacts(board) {
    factList.textContent = "";
    const facts = board.facts ?? [];
    if (facts.length === 0) {
      factList.append(el("div", "hint", "还没有探索事实"));
      return;
    }
    for (const fact of facts) {
      const row = el("div", "rule-row");
      const main = el("div", "rule-main");
      const head = el("div", "rule-head");
      head.append(
        el(
          "span",
          `badge ${fact.kind === "negative" ? "" : "ok"}`,
          FACT_KIND_LABELS[fact.kind] ?? fact.kind,
        ),
        el(
          "span",
          "hint",
          `${fact.source || ""}${fact.node_key ? ` · 节点 ${fact.node_key}` : ""}`,
        ),
        el("span", "time", formatDateTime(fact.created_at)),
      );
      main.append(head);
      main.append(el("div", "rule-detail", fact.content));
      const meta = [];
      if (fact.asset_ids?.length) meta.push(`资产 ${fact.asset_ids.join(",")}`);
      if (fact.evidence_ids?.length) meta.push(`证据 ${fact.evidence_ids.join(",")}`);
      if (meta.length) main.append(el("div", "hint", meta.join(" · ")));
      appendEvidenceDetails(main, fact);
      row.append(main);
      factList.append(row);
    }
  }

  function renderFindings(board) {
    const coverage = board.coverage;
    if (coverage) {
      coverageLine.textContent = coverage.assets_total
        ? `资产覆盖 ${coverage.covered}/${coverage.assets_total}（${Math.round(coverage.coverage_percent ?? 0)}%）· 未覆盖 ${coverage.uncovered}`
        : "资产覆盖 0/0 · 会话未绑定资产组或没有授权资产（可在会话头「资产组」绑定）";
    } else {
      coverageLine.textContent = "";
    }
    coverageLink.href = state.sessionId ? `#/plan/${encodeURIComponent(state.sessionId)}` : "#/";
    assetsLink.href = "#/assets";

    // 锚定资产下拉（从本会话资产清单点选，不手写 id）
    const assets = board.assets ?? [];
    const selected = new Set(
      Array.from(assetSelect.selectedOptions ?? []).map((option) => option.value),
    );
    assetSelect.textContent = "";
    if (assets.length === 0) {
      const option = document.createElement("option");
      option.value = "";
      option.textContent = "（本会话未授权任何资产：会话头绑定资产组或用 asset_upsert 登记）";
      option.disabled = true;
      option.selected = true;
      assetSelect.append(option);
    } else {
      for (const asset of assets) {
        const option = document.createElement("option");
        option.value = asset.id;
        option.textContent = `${asset.kind} · ${asset.value}${asset.label ? `（${asset.label}）` : ""}`;
        if (selected.has(asset.id)) option.selected = true;
        assetSelect.append(option);
      }
    }

    renderFacts(board);
    findingList.textContent = "";
    const all = board.findings ?? [];
    const findings = all.filter((f) => INTELLIGENCE_KINDS.includes(f.kind));
    if (findings.length === 0) {
      findingList.append(
        el(
          "div",
          "hint",
          all.length > 0
            ? "还没有共享情报（过程流水已移到通道面板）"
            : "还没有共享情报",
        ),
      );
      return;
    }
    for (const finding of findings) {
      const row = el("div", "rule-row");
      const main = el("div", "rule-main");
      const head = el("div", "rule-head");
      head.append(
        el("span", "badge", FINDING_KIND_LABELS[finding.kind] ?? finding.kind),
        el("span", "hint", finding.source || ""),
        el("span", "time", formatDateTime(finding.created_at)),
      );
      main.append(head);
      main.append(el("div", "rule-detail", finding.content));
      if (finding.task_id) {
        main.append(el("div", "hint", "关联任务：" + finding.task_id));
      }
      const reviewBits = [];
      if (finding.verification_status) reviewBits.push(`验证：${finding.verification_status}`);
      if (finding.model_verdict?.conclusion) {
        const conclusionLabels = { supports: "证据支持", contradicts: "证据矛盾", insufficient: "证据不足" };
        const confidence = finding.model_verdict.confidence == null ? "" : `（置信 ${Number(finding.model_verdict.confidence).toFixed(2)}）`;
        reviewBits.push(`模型审核：${conclusionLabels[finding.model_verdict.conclusion] ?? finding.model_verdict.conclusion}${confidence}`);
      }
      if (finding.verification_note) reviewBits.push(`备注：${finding.verification_note}`);
      if (reviewBits.length > 0) main.append(el("div", "hint", reviewBits.join(" · ")));
      appendEvidenceDetails(main, finding);
      row.append(main);
      findingList.append(row);
    }
  }

  addForm.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (!state.sessionId) {
      showNotice(addNotice, "bad", "请先选择会话");
      return;
    }
    const title = titleInput.value.trim();
    if (!title) {
      showNotice(addNotice, "bad", "请填写任务标题");
      return;
    }
    try {
      await api.createTask(state.sessionId, {
        title,
        description: descInput.value.trim() || undefined,
        acceptance: acceptanceInput.value.trim() || undefined,
        owner: ownerInput.value.trim() || undefined,
      });
      titleInput.value = "";
      descInput.value = "";
      acceptanceInput.value = "";
      showNotice(addNotice, "ok", `已添加任务「${title}」`);
      await refresh();
    } catch (error) {
      showNotice(addNotice, "bad", describeError(error));
    }
  });

  findingForm.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (!state.sessionId) {
      showNotice(findingNotice, "bad", "请先选择会话");
      return;
    }
    const content = contentInput.value.trim();
    if (!content) {
      showNotice(findingNotice, "bad", "请填写情报内容");
      return;
    }
    try {
      const assetIds = Array.from(assetSelect.selectedOptions ?? [])
        .map((option) => option.value)
        .filter((value) => value);
      await api.createFinding(state.sessionId, {
        kind: kindSelect.value,
        content,
        asset_ids: assetIds,
      });
      contentInput.value = "";
      for (const option of assetSelect.selectedOptions ?? []) {
        option.selected = false;
      }
      showNotice(findingNotice, "ok", "已写入数据共享（只读看板）并同步探索图");
      await refresh();
    } catch (error) {
      showNotice(findingNotice, "bad", describeError(error));
    }
  });

  return {
    elements: [addCard, boardCard, findingCard],
    notice: boardNotice,
    grid: boardGrid,
    renderTasks,
    renderFindings,
  };
}
