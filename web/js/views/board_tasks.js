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
  acceptanceInput.placeholder = "验收标准（可判定，如：cargo test 通过 / out.txt 存在）";
  acceptanceField.append(el("span", null, "验收标准"), acceptanceInput);
  const ownerField = el("label", "field");
  const ownerInput = document.createElement("input");
  ownerInput.type = "text";
  ownerInput.placeholder = "负责人（executor / judge / user…）";
  ownerInput.value = "executor";
  ownerField.append(el("span", null, "负责人"), ownerInput);
  const addActions = el("div", "form-actions");
  const addButton = el("button", "primary", "＋ 添加任务");
  addButton.type = "submit";
  addActions.append(addButton);
  addForm.append(titleField, descField, acceptanceField, ownerField, addActions);
  const addNotice = el("div");
  addCard.append(addForm, addNotice);

  // ---------------- 白板列 ----------------
  const boardCard = el("section", "card");
  boardCard.append(el("h3", null, "任务白板"));
  const boardNotice = el("div");
  const boardGrid = el("div", "board-grid");
  boardCard.append(boardNotice, boardGrid);

  // ---------------- 数据共享（只读看板） ----------------
  const findingCard = el("section", "card");
  findingCard.append(el("h3", null, "数据共享（只读看板）"));
  findingCard.append(el("p", "hint", "只读看板：展示共享的事实与证据，供所有智能体与用户查阅；审核 / POE / 重测在「审批工作台」。"));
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
  const findingActions = el("div", "form-actions");
  const findingButton = el("button", "primary", "共享情报");
  findingButton.type = "submit";
  findingActions.append(findingButton);
  findingForm.append(kindField, contentField, findingActions);
  const findingNotice = el("div");
  findingCard.append(findingList, findingForm, findingNotice);

  function taskAction(task, status, label, className = "") {
    const button = el("button", className, label);
    button.type = "button";
    button.addEventListener("click", async () => {
      try {
        const patch = { status };
        if (status === "review") {
          const summary = window.prompt("结果概要（提交验收必填）", task.result_summary || "");
          if (summary === null) return;
          patch.result_summary = summary;
        }
        if (status === "rejected") {
          const note = window.prompt("驳回原因", task.review_note || "");
          if (note === null) return;
          patch.review_note = note;
        }
        if (status === "done") {
          patch.review_note = task.review_note || "人工验收通过";
        }
        await api.updateTask(task.id, patch);
        showNotice(boardNotice, "ok", `任务「${task.title}」已更新为 ${STATUS_LABELS[status] ?? status}`);
        await refresh();
      } catch (error) {
        showNotice(boardNotice, "bad", describeError(error));
      }
    });
    return button;
  }

  function renderTasks(board) {
    boardGrid.textContent = "";
    const tasks = board.tasks ?? [];
    for (const column of COLUMNS) {
      const items = tasks.filter((task) => column.statuses.includes(task.status));
      const col = el("div", "board-col");
      const colHead = el("div", "board-col-head");
      colHead.append(el("strong", null, column.title), el("span", "badge", String(items.length)));
      col.append(colHead);
      if (items.length === 0) {
        col.append(el("div", "hint", "（空）"));
      }
      for (const task of items) {
        const card = el("div", `task-card status-${task.status}`);
        const top = el("div", "task-card-head");
        top.append(el("strong", null, task.title));
        if (task.plan_node_key) top.append(el("span", "tag", task.plan_node_key));
        top.append(el("span", `badge status-badge-${task.status}`, STATUS_LABELS[task.status] ?? task.status));
        card.append(top);
        const meta = [
          task.owner ? `负责人：${task.owner}` : null,
          task.id,
          task.updated_at ? `更新 ${formatDateTime(task.updated_at)}` : null,
        ]
          .filter(Boolean)
          .join(" · ");
        card.append(el("div", "hint", meta));
        if (task.description) card.append(el("div", "task-desc", task.description));
        if (task.acceptance) card.append(el("div", "task-acceptance", `验收：${task.acceptance}`));
        if (task.result_summary) card.append(el("div", "task-summary", `结果概要：${task.result_summary}`));
        if (task.review_note) card.append(el("div", "task-review", `验收说明：${task.review_note}`));
        const actions = el("div", "task-actions");
        if (task.status === "pending") actions.append(taskAction(task, "dispatched", "下发"));
        if (task.status === "dispatched") actions.append(taskAction(task, "in_progress", "开始"));
        if (task.status === "in_progress") actions.append(taskAction(task, "review", "提交验收"));
        if (task.status === "review") {
          actions.append(taskAction(task, "done", "验收通过", "primary"));
          actions.append(taskAction(task, "rejected", "驳回", "danger"));
        }
        if (task.status === "rejected" || task.status === "failed") {
          actions.append(taskAction(task, "in_progress", "重新开始"));
        }
        const spawnSub = el("button", null, "派生子代理");
        spawnSub.type = "button";
        spawnSub.addEventListener("click", () => attachTask(task));
        actions.append(spawnSub);
        const remove = el("button", null, "删除");
        remove.type = "button";
        remove.addEventListener("click", async () => {
          try {
            await api.deleteTask(task.id);
            showNotice(boardNotice, "ok", `已删除任务「${task.title}」`);
            await refresh();
          } catch (error) {
            showNotice(boardNotice, "bad", describeError(error));
          }
        });
        actions.append(remove);
        card.append(actions);
        col.append(card);
      }
      boardGrid.append(col);
    }
  }

  function renderFindings(board) {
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
      await api.createFinding(state.sessionId, { kind: kindSelect.value, content });
      contentInput.value = "";
      showNotice(findingNotice, "ok", "已写入数据共享（只读看板）");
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
