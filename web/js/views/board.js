/* 任务白板 / 多智能体执行监测（#/tasks 或 #/tasks/:sessionId）：
 * - 多智能体监测：每个角色的绑定模型链、活跃状态、任务统计、当前任务；执行器可见的已启用工具列表
 * - 子代理面板（board_subagents.js）：派发表单 + 子代理卡片 + 查看过程
 * - 任务区（board_tasks.js）：添加任务、任务胶囊墙（点「详情」查看与操作）、数据共享（只读看板）
 * - finding 的审核 / POE / 重测在「审批工作台」（review.js）
 */

import { api } from "../api.js";
import { createSubagentPanel } from "./board_subagents.js";
import { createTaskPanels } from "./board_tasks.js";
import { describeError, el, formatDateTime, preparePage, showNotice } from "./ui.js";
import { STATUS_LABELS, roleLabel } from "./board_labels.js";


export function mountBoard(root, options = {}) {
  const container = preparePage(
    root,
    "任务白板",
    "任务胶囊墙 + 多智能体执行监测：任务分解 / 下发 / 状态更新（done 表示执行完成，不等同漏洞审核通过）；点击胶囊「详情」查看并操作；子代理并行执行；下方「数据共享（只读看板）」展示事实与证据，审核 / POE / 重测在「审批工作台」。",
  );

  const state = {
    sessionId: options.sessionId || null,
    sessions: [],
    board: null,
    auto: true,
    notice: null,
    timer: null,
  };

  // ---------------- 顶部：会话选择 + 刷新 ----------------
  const headCard = el("section", "card");
  const headRow = el("div", "form-actions");
  const sessionSelect = document.createElement("select");
  sessionSelect.style.minWidth = "260px";
  sessionSelect.addEventListener("change", () => {
    const id = sessionSelect.value;
    if (id) {
      window.location.hash = `#/tasks/${encodeURIComponent(id)}`;
    }
  });
  const refreshButton = el("button", "primary", "刷新");
  refreshButton.type = "button";
  const autoLabel = el("label", "switch");
  const autoCheck = document.createElement("input");
  autoCheck.type = "checkbox";
  autoCheck.checked = true;
  const autoTrack = el("span", "track");
  autoLabel.append(autoCheck, autoTrack, el("span", null, "自动刷新（3s）"));
  autoCheck.addEventListener("change", () => {
    state.auto = autoCheck.checked;
  });
  const runInfo = el("span", "hint");
  headRow.append(sessionSelect, refreshButton, autoLabel, runInfo);
  headCard.append(headRow);
  const headNotice = el("div");
  headCard.append(headNotice);
  container.append(headCard);

  // ---------------- 多智能体监测 ----------------
  const agentCard = el("section", "card");
  agentCard.append(el("h3", null, "多智能体监测"));
  const agentGrid = el("div", "agent-grid");
  agentCard.append(agentGrid);
  const toolsBox = el("details", "tools-box");
  const toolsSummary = el("summary");
  toolsSummary.textContent = "执行器可见的已启用工具列表";
  const toolsList = el("div", "tools-list");
  toolsBox.append(toolsSummary, toolsList);
  agentCard.append(toolsBox);
  container.append(agentCard);


  // 子代理面板与任务/数据共享面板（0.2.0 从本文件拆出）
  const subagentPanel = createSubagentPanel({ state, refresh });
  container.append(subagentPanel.element);
  const taskPanels = createTaskPanels({ state, refresh, attachTask: subagentPanel.attachTask });
  container.append(...taskPanels.elements);

  // ---------------- 渲染 ----------------
  function renderSessions() {
    sessionSelect.textContent = "";
    if (state.sessions.length === 0) {
      const option = document.createElement("option");
      option.value = "";
      option.textContent = "（还没有会话）";
      sessionSelect.append(option);
      return;
    }
    for (const session of state.sessions) {
      const option = document.createElement("option");
      option.value = session.id;
      const archived = session.archived_at ? " · 已归档" : "";
      option.textContent = `${session.title || session.id}（${session.id}）${archived}`;
      sessionSelect.append(option);
    }
    if (state.sessionId) {
      sessionSelect.value = state.sessionId;
    } else {
      state.sessionId = state.sessions[0].id;
      sessionSelect.value = state.sessionId;
    }
  }

  function renderAgents(board) {
    agentGrid.textContent = "";
    const agents = board.agents ?? [];
    for (const agent of agents) {
      const card = el("div", `agent-card${agent.status === "active" ? " active" : ""}`);
      const head = el("div", "agent-head");
      head.append(el("strong", null, roleLabel(agent.role)));
      head.append(
        el(
          "span",
          `badge ${agent.status === "active" ? "ok" : agent.status === "assigned" ? "running" : ""}`,
          agent.status === "active" ? "执行中" : agent.status === "assigned" ? "有任务" : "空闲",
        ),
      );
      card.append(head);
      const chain = (agent.chain ?? []).join(" → ");
      card.append(el("div", "agent-chain", agent.bound ? `模型：${chain}` : "模型：未绑定（用默认激活模型兜底）"));
      if ((agent.missing ?? []).length > 0) {
        card.append(el("div", "hint", `缺失 profile：${agent.missing.join("、")}`));
      }
      const tasks = agent.tasks ?? {};
      card.append(
        el(
          "div",
          "agent-tasks",
          `任务：分配 ${tasks.assigned ?? 0} · 进行中 ${tasks.in_progress ?? 0} · 执行完成 ${tasks.done ?? 0} · 失败 ${tasks.failed ?? 0} · 已跳过 ${tasks.skipped ?? 0}`,
        ),
      );
      if (agent.current_task) {
        card.append(el("div", "hint", `当前：${agent.current_task.title}（${STATUS_LABELS[agent.current_task.status] ?? agent.current_task.status}）`));
      }
      agentGrid.append(card);
    }
    if (agents.length === 0) {
      agentGrid.append(el("div", "hint", "（没有角色信息）"));
    }
    const tools = board.tools ?? [];
    toolsSummary.textContent = `执行器可见的已启用工具列表（共 ${tools.length} 个）`;
    toolsList.textContent = "";
    if (tools.length === 0) {
      toolsList.append(el("div", "hint", "（当前没有已启用工具）"));
    }
    for (const tool of tools) {
      const row = el("div", "tools-row");
      row.append(
        el("span", "tag", tool.source === "cli" ? "CLI" : "内置"),
        el("strong", null, tool.name),
        el("span", "tool-risk", `风险 ${tool.risk ?? "?"}`),
        el("span", "hint", tool.description || ""),
      );
      if (tool.command) {
        row.append(el("div", "tool-cmd", `命令：${tool.command} ${(tool.args ?? []).join(" ")}`.trim()));
      }
      if (tool.params) {
        row.append(el("div", "tool-cmd", `参数 schema：${JSON.stringify(tool.params)}`));
      }
      toolsList.append(row);
    }
  }


  function renderBoard() {
    const board = state.board;
    if (!board) return;
    const run = board.run;
    runInfo.textContent = run
      ? `当前运行：${run.id} · ${run.status}${run.goal ? ` · ${run.goal}` : ""}${run.started_at ? ` · 开始 ${formatDateTime(run.started_at)}` : ""}`
      : "当前没有活动运行";
    renderAgents(board);
    subagentPanel.render(board);
    taskPanels.renderTasks(board);
    taskPanels.renderFindings(board);
  }

  async function refresh() {
    if (!state.sessionId) {
      taskPanels.grid.textContent = "";
      showNotice(taskPanels.notice, "bad", "请先在工作台创建一个会话");
      return;
    }
    try {
      state.board = await api.board(state.sessionId);
      renderBoard();
      showNotice(headNotice, "", "");
    } catch (error) {
      showNotice(headNotice, "bad", describeError(error));
    }
  }

  async function loadSessions() {
    try {
      // 白板要能回看历史：包含已归档会话（归档只限制继续运行，不限制查看）。
      const payload = await api.listSessions("all", 200);
      state.sessions = payload.sessions ?? [];
      if (state.sessionId && !state.sessions.some((session) => session.id === state.sessionId)) {
        state.sessions.unshift({ id: state.sessionId, title: state.sessionId });
      }
      renderSessions();
      await refresh();
    } catch (error) {
      showNotice(headNotice, "bad", describeError(error));
    }
  }


  refreshButton.addEventListener("click", refresh);
  loadSessions();
  state.timer = setInterval(() => {
    if (state.auto) {
      refresh();
    }
  }, 3000);
  return () => {
    if (state.timer) clearInterval(state.timer);
  };
}
