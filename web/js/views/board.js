/* 任务白板 / 多智能体执行监测（#/tasks 或 #/tasks/:sessionId）：
 * - 任务白板：待下发 / 进行中 / 待验收 / 已验收 / 驳回·失败 列，支持手工添加、下发、状态更新、验收通过 / 驳回、删除
 * - 多智能体监测：每个角色的绑定模型链、活跃状态、任务统计、当前任务；以及执行器可见的已启用工具列表
 * - 关键情报共享：列表 + 手工添加（智能体可用 board_finding_add / task_board_* 工具写入）
 */

import { api } from "../api.js";
import { describeError, el, formatDateTime, preparePage, showNotice } from "./ui.js";

const ROLE_LABELS = {
  planner: "规划器",
  executor: "执行器",
  judge: "验收器",
  compactor: "压缩器",
  memory: "记忆",
  digest: "消化器",
  worker: "工人",
};

const COLUMNS = [
  { key: "pending", title: "待下发", statuses: ["pending"] },
  { key: "active", title: "进行中", statuses: ["dispatched", "in_progress"] },
  { key: "review", title: "待验收", statuses: ["review"] },
  { key: "done", title: "已验收", statuses: ["done"] },
  { key: "failed", title: "驳回 / 失败", statuses: ["rejected", "failed"] },
];

const STATUS_LABELS = {
  pending: "待下发",
  dispatched: "已下发",
  in_progress: "进行中",
  review: "待验收",
  done: "验收通过",
  rejected: "已驳回",
  failed: "失败",
};

const FINDING_VERIFICATION_LABELS = {
  unverified: "未验证",
  needs_retest: "待重测",
  verified: "已验证",
  false_positive: "误报",
};

const FINDING_POE_LABELS = {
  poc: "POE·POC",
  exploit: "POE·Exploit",
  confirmed: "POE·已确认",
};

const FINDING_KIND_LABELS = {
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

const FINDING_KINDS = [
  ["insight", "发现"],
  ["risk", "风险"],
  ["decision", "决策"],
  ["fact", "事实"],
  ["result_summary", "执行器结果概要"],
  ["document", "文档摘要/路径"],
  ["execution_error", "执行错误"],
  ["verification", "验证器验证结果"],
  ["problem", "存在问题"],
];

function roleLabel(role) {
  return ROLE_LABELS[role] ?? role;
}

export function mountBoard(root, options = {}) {
  const container = preparePage(
    root,
    "任务白板",
    "任务工作情况管理 + 多智能体执行监测：任务分解 / 下发 / 状态更新 / 验收，智能体结果概要与关键情报共享。",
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

  // ---------------- 子代理 ----------------
  const subCard = el("section", "card");
  subCard.append(el("h3", null, "子代理（独立子会话并行执行）"));
  subCard.append(
    el(
      "p",
      "hint",
      "子代理共享当前工作空间、任务白板、关键情报与记忆召回；每个子代理有独立子会话（可点「查看过程」看消息流/通道/回放）。父代理可自动/手动派生，也可在此人工派发、纠偏与取消。",
    ),
  );
  const subNotice = el("div");
  const subGrid = el("div", "agent-grid subagent-grid");
  const subForm = el("form", "form-grid");
  const subTitleInput = document.createElement("input");
  subTitleInput.type = "text";
  subTitleInput.placeholder = "子代理任务标题";
  const subTitleField = el("label", "field");
  subTitleField.append(el("span", null, "标题 *"), subTitleInput);
  const subRoleInput = document.createElement("input");
  subRoleInput.type = "text";
  subRoleInput.placeholder = "executor / judge / researcher…";
  subRoleInput.value = "executor";
  const subRoleField = el("label", "field");
  subRoleField.append(el("span", null, "角色"), subRoleInput);
  const subAcceptanceInput = document.createElement("input");
  subAcceptanceInput.type = "text";
  subAcceptanceInput.placeholder = "验收标准（可选）";
  const subAcceptanceField = el("label", "field");
  subAcceptanceField.append(el("span", null, "验收标准"), subAcceptanceInput);
  const subInstructionInput = document.createElement("textarea");
  subInstructionInput.rows = 3;
  subInstructionInput.placeholder = "给子代理的完整任务指令（目标 / 边界 / 完成标准）";
  const subInstructionField = el("label", "field wide");
  subInstructionField.append(el("span", null, "指令 *"), subInstructionInput);
  let spawnTaskId = null;
  const subTaskHint = el("span", "hint");
  const subActions = el("div", "form-actions");
  const subSpawnButton = el("button", "primary", "＋ 派生子代理");
  subSpawnButton.type = "submit";
  const subClearTask = el("button", null, "取消关联任务");
  subClearTask.type = "button";
  subClearTask.hidden = true;
  subActions.append(subSpawnButton, subTaskHint, subClearTask);
  subForm.append(
    subTitleField,
    subRoleField,
    subAcceptanceField,
    subInstructionField,
    subActions,
  );
  subCard.append(subForm, subNotice, subGrid);
  container.append(subCard);

  subClearTask.addEventListener("click", () => {
    spawnTaskId = null;
    subClearTask.hidden = true;
    subTaskHint.textContent = "";
  });

  function subagentStatusLabel(status) {
    return (
      {
        queued: "排队中",
        running: "运行中",
        done: "已完成",
        failed: "失败",
        cancelled: "已取消",
      }[status] ?? status
    );
  }

  async function openSubagentDetail(id) {
    try {
      const payload = await api.getSubagent(id);
      const sub = payload.subagent ?? {};
      const backdrop = el("div", "modal-backdrop");
      const modal = el("div", "modal");
      const head = el("div", "modal-head");
      head.append(el("h3", null, `子代理：${sub.name || id}`));
      const close = el("button", null, "关闭");
      close.type = "button";
      head.append(close);
      modal.append(head);
      modal.append(
        el(
          "div",
          "hint",
          `id=${sub.id} · 角色=${sub.role} · 状态=${subagentStatusLabel(sub.status)} · 子会话=${sub.child_session_id} · 任务=${sub.task_id || "-"} · 深度=${sub.depth ?? "?"}`,
        ),
      );
      modal.append(
        el(
          "div",
          "hint",
          `创建 ${formatDateTime(sub.created_at)}${sub.started_at ? ` · 开始 ${formatDateTime(sub.started_at)}` : ""}${sub.ended_at ? ` · 结束 ${formatDateTime(sub.ended_at)}` : ""}`,
        ),
      );
      if (sub.instruction) {
        modal.append(el("div", "task-desc", `指令：${sub.instruction}`));
      }
      if (sub.result_summary) {
        modal.append(el("div", "task-summary", `结果概要：${sub.result_summary}`));
      }
      if (sub.error) {
        modal.append(el("div", "task-review", `错误：${sub.error}`));
      }
      const links = el("div", "form-actions");
      if (sub.child_session_id) {
        const channelLink = el("a", null, "查看子会话通道");
        channelLink.href = `#/channel/${encodeURIComponent(sub.child_session_id)}`;
        links.append(channelLink);
      }
      modal.append(links);
      // 子代理的待审批 / 待回答（在父界面直接处理）
      if (sub.child_session_id) {
        try {
          const [approvalsPayload, questionsPayload] = await Promise.all([
            api.approvals(sub.child_session_id),
            api.questions(sub.child_session_id),
          ]);
          const pendingApprovals = approvalsPayload.approvals ?? [];
          const pendingQuestions = questionsPayload.questions ?? [];
          if (pendingApprovals.length > 0) {
            modal.append(el("h4", null, `待审批（${pendingApprovals.length}）`));
            for (const approval of pendingApprovals) {
              const row = el("div", "approval-card");
              row.append(
                el("div", "hint", `工具 ${approval.tool_name} · 风险 ${approval.risk}${approval.rule_hit ? ` · 规则 ${approval.rule_hit}` : ""}`),
              );
              row.append(el("pre", null, JSON.stringify(approval.args ?? {}, null, 2)));
              const btns = el("div", "form-actions");
              const allow = el("button", "primary", "允许一次");
              allow.type = "button";
              allow.addEventListener("click", async () => {
                try {
                  await api.decideApproval(approval.approval_id, "allow_once", approval.args_hash);
                  backdrop.remove();
                  await openSubagentDetail(id);
                } catch (error) {
                  showNotice(subNotice, "bad", describeError(error));
                }
              });
              const deny = el("button", "danger", "拒绝");
              deny.type = "button";
              deny.addEventListener("click", async () => {
                try {
                  await api.decideApproval(approval.approval_id, "deny", approval.args_hash);
                  backdrop.remove();
                  await openSubagentDetail(id);
                } catch (error) {
                  showNotice(subNotice, "bad", describeError(error));
                }
              });
              btns.append(allow, deny);
              row.append(btns);
              modal.append(row);
            }
          }
          if (pendingQuestions.length > 0) {
            modal.append(el("h4", null, `待回答（${pendingQuestions.length}）`));
            for (const question of pendingQuestions) {
              const row = el("div", "approval-card question-card");
              const promptText = question.prompt?.question ?? JSON.stringify(question.prompt ?? {});
              row.append(el("div", "hint", promptText));
              const buttons = el("div", "form-actions");
              const options = question.prompt?.options ?? [];
              for (const option of options) {
                const btn = el("button", null, option);
                btn.type = "button";
                btn.addEventListener("click", async () => {
                  try {
                    await api.answerQuestion(question.question_id, option);
                    backdrop.remove();
                    await openSubagentDetail(id);
                  } catch (error) {
                    showNotice(subNotice, "bad", describeError(error));
                  }
                });
                buttons.append(btn);
              }
              const answerBtn = el("button", "primary", "回答…");
              answerBtn.type = "button";
              answerBtn.addEventListener("click", async () => {
                const answer = window.prompt(promptText, "");
                if (!answer) return;
                try {
                  await api.answerQuestion(question.question_id, answer);
                  backdrop.remove();
                  await openSubagentDetail(id);
                } catch (error) {
                  showNotice(subNotice, "bad", describeError(error));
                }
              });
              buttons.append(answerBtn);
              row.append(buttons);
              modal.append(row);
            }
          }
        } catch {
          // 子代理无待处理审批/提问时忽略
        }
      }
      const findings = payload.findings ?? [];
      if (findings.length > 0) {
        modal.append(el("h4", null, "关联关键情报"));
        const list = el("div", "rule-list");
        for (const finding of findings) {
          const row = el("div", "rule-row");
          row.append(
            el("span", "badge", FINDING_KIND_LABELS[finding.kind] ?? finding.kind),
            el("div", "rule-detail", finding.content),
          );
          list.append(row);
        }
        modal.append(list);
      }
      const messages = payload.messages ?? [];
      modal.append(el("h4", null, `子会话最近消息（${messages.length}）`));
      const msgList = el("div", "rule-list");
      for (const message of messages.slice(-20)) {
        const content =
          message.content?.text ??
          (typeof message.content === "string" ? message.content : JSON.stringify(message.content ?? {}));
        const row = el("div", "rule-row");
        row.append(
          el("span", "tag", message.role),
          el("div", "rule-detail", String(content).slice(0, 500)),
        );
        msgList.append(row);
      }
      if (messages.length === 0) {
        msgList.append(el("div", "hint", "（暂无消息）"));
      }
      modal.append(msgList);
      backdrop.append(modal);
      document.body.append(backdrop);
      close.addEventListener("click", () => backdrop.remove());
      backdrop.addEventListener("click", (event) => {
        if (event.target === backdrop) backdrop.remove();
      });
    } catch (error) {
      showNotice(subNotice, "bad", describeError(error));
    }
  }

  function renderSubagents(board) {
    subGrid.textContent = "";
    const subagents = board.subagents ?? [];
    if (subagents.length === 0) {
      subGrid.append(el("div", "hint", "还没有子代理（父代理可自动派生，也可用上方表单人工派发）"));
      return;
    }
    for (const sub of subagents) {
      const card = el("div", `agent-card subagent-card status-${sub.status}`);
      const head = el("div", "agent-head");
      head.append(el("strong", null, sub.name));
      head.append(
        el(
          "span",
          `badge ${sub.status === "running" ? "ok" : sub.status === "failed" ? "bad" : ""}`,
          subagentStatusLabel(sub.status),
        ),
      );
      card.append(head);
      card.append(el("div", "agent-chain", `id=${sub.id} · 角色=${sub.role} · 深度=${sub.depth}`));
      card.append(
        el(
          "div",
          "hint",
          `创建 ${formatDateTime(sub.created_at)}${sub.started_at ? ` · 开始 ${formatDateTime(sub.started_at)}` : ""}${sub.ended_at ? ` · 结束 ${formatDateTime(sub.ended_at)}` : ""}`,
        ),
      );
      if (sub.task_id) {
        card.append(el("div", "hint", `关联任务：${sub.task_id}`));
      }
      if (sub.result_summary) {
        card.append(el("div", "task-summary", `结果概要：${sub.result_summary}`));
      }
      if (sub.error) {
        card.append(el("div", "task-review", `错误：${sub.error}`));
      }
      const actions = el("div", "task-actions");
      const view = el("button", null, "查看过程");
      view.type = "button";
      view.addEventListener("click", () => openSubagentDetail(sub.id));
      actions.append(view);
      if (sub.status === "running" || sub.status === "queued") {
        const steer = el("button", null, "纠偏");
        steer.type = "button";
        steer.addEventListener("click", async () => {
          const message = window.prompt(`给子代理「${sub.name}」的纠偏/补充指令`, "");
          if (!message || !message.trim()) return;
          try {
            await api.steerSubagent(sub.id, message.trim());
            showNotice(subNotice, "ok", `已发送纠偏指令给 ${sub.name}`);
          } catch (error) {
            showNotice(subNotice, "bad", describeError(error));
          }
        });
        const cancel = el("button", "danger", "取消");
        cancel.type = "button";
        cancel.addEventListener("click", async () => {
          try {
            await api.cancelSubagent(sub.id);
            showNotice(subNotice, "ok", `已取消 ${sub.name}`);
            await refresh();
          } catch (error) {
            showNotice(subNotice, "bad", describeError(error));
          }
        });
        actions.append(steer, cancel);
      }
      card.append(actions);
      subGrid.append(card);
    }
  }

  subForm.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (!state.sessionId) {
      showNotice(subNotice, "bad", "请先选择会话");
      return;
    }
    const title = subTitleInput.value.trim();
    const instruction = subInstructionInput.value.trim();
    if (!title || !instruction) {
      showNotice(subNotice, "bad", "请填写子代理标题与指令");
      return;
    }
    try {
      await api.createSubagent(state.sessionId, {
        title,
        instruction,
        role: subRoleInput.value.trim() || undefined,
        acceptance: subAcceptanceInput.value.trim() || undefined,
        task_id: spawnTaskId || undefined,
      });
      subTitleInput.value = "";
      subInstructionInput.value = "";
      subAcceptanceInput.value = "";
      spawnTaskId = null;
      subClearTask.hidden = true;
      subTaskHint.textContent = "";
      showNotice(subNotice, "ok", `已派生子代理「${title}」`);
      await refresh();
    } catch (error) {
      showNotice(subNotice, "bad", describeError(error));
    }
  });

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
  container.append(addCard);

  // ---------------- 白板列 ----------------
  const boardCard = el("section", "card");
  boardCard.append(el("h3", null, "任务白板"));
  const boardNotice = el("div");
  const boardGrid = el("div", "board-grid");
  boardCard.append(boardNotice, boardGrid);
  container.append(boardCard);

  // ---------------- 关键情报共享 ----------------
  const findingCard = el("section", "card");
  findingCard.append(el("h3", null, "关键情报共享"));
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
  contentInput.placeholder = "关键情报内容（智能体也可通过 board_finding_add 共享）";
  contentField.append(el("span", null, "内容 *"), contentInput);
  const findingActions = el("div", "form-actions");
  const findingButton = el("button", "primary", "共享情报");
  findingButton.type = "submit";
  findingActions.append(findingButton);
  findingForm.append(kindField, contentField, findingActions);
  const findingNotice = el("div");
  findingCard.append(findingList, findingForm, findingNotice);
  container.append(findingCard);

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
      option.textContent = `${session.title || session.id}（${session.id}）`;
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
          `任务：分配 ${tasks.assigned ?? 0} · 进行中 ${tasks.in_progress ?? 0} · 待验收 ${tasks.review ?? 0} · 已验收 ${tasks.done ?? 0} · 失败 ${tasks.failed ?? 0}`,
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
        spawnSub.addEventListener("click", () => {
          spawnTaskId = task.id;
          subTaskHint.textContent = `已关联任务：${task.id}（${task.title}）`;
          subClearTask.hidden = false;
          subTitleInput.value = task.title;
          subAcceptanceInput.value = task.acceptance || "";
          subInstructionInput.value = `完成任务：${task.title}（任务 id ${task.id}）。${task.description ? `\n说明：${task.description}` : ""}${task.acceptance ? `\n验收标准：${task.acceptance}` : ""}\n完成后把任务置为 review 并填写结果概要。`;
          subTitleInput.scrollIntoView();
          subTitleInput.focus();
          showNotice(subNotice, "ok", `已把任务「${task.title}」填入子代理派发表单，补全后点「派生子代理」`);
        });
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
    const findings = board.findings ?? [];
    if (findings.length === 0) {
      findingList.append(el("div", "hint", "还没有共享情报"));
      return;
    }
    for (const finding of findings) {
      const row = el("div", "rule-row");
      const main = el("div", "rule-main");
      const head = el("div", "rule-head");
      const status = finding.verification_status || "unverified";
      const poe = finding.poe_level || "poc";
      head.append(
        el("span", "badge", FINDING_KIND_LABELS[finding.kind] ?? finding.kind),
        el(
          "span",
          `badge ${status === "verified" ? "ok" : status === "false_positive" ? "running" : ""}`,
          FINDING_VERIFICATION_LABELS[status] ?? status,
        ),
        el("span", "tag", FINDING_POE_LABELS[poe] ?? poe),
        el("span", "hint", finding.source || ""),
        el("span", "time", formatDateTime(finding.created_at)),
      );
      main.append(head);
      main.append(el("div", "rule-detail", finding.content));
      const metaParts = [];
      if (finding.task_id) metaParts.push(`关联任务：${finding.task_id}`);
      if (finding.retest_count > 0) {
        metaParts.push(`已重测 ${finding.retest_count} 次${finding.retest_task_id ? `（任务 ${finding.retest_task_id}）` : ""}`);
      }
      if (finding.verified_by) metaParts.push(`验证人：${finding.verified_by}${finding.verified_at ? ` · ${formatDateTime(finding.verified_at)}` : ""}`);
      if (finding.verification_note) metaParts.push(`备注：${finding.verification_note}`);
      if ((finding.evidence_ids ?? []).length > 0) metaParts.push(`证据：${finding.evidence_ids.join("、")}`);
      if (metaParts.length > 0) main.append(el("div", "hint", metaParts.join(" · ")));

      const actions = el("div", "form-actions");
      const reviewBtn = el("button", null, "审核 / POE");
      reviewBtn.type = "button";
      const retestBtn = el("button", null, "发起重测");
      retestBtn.type = "button";
      const historyBtn = el("button", null, "历史");
      historyBtn.type = "button";
      actions.append(reviewBtn, retestBtn, historyBtn);
      main.append(actions);

      const editor = el("div", "form-grid");
      editor.hidden = true;
      const statusSelect = document.createElement("select");
      for (const [value, label] of Object.entries(FINDING_VERIFICATION_LABELS)) {
        const option = document.createElement("option");
        option.value = value;
        option.textContent = label;
        statusSelect.append(option);
      }
      statusSelect.value = status;
      const poeSelect = document.createElement("select");
      for (const [value, label] of Object.entries(FINDING_POE_LABELS)) {
        const option = document.createElement("option");
        option.value = value;
        option.textContent = label;
        poeSelect.append(option);
      }
      poeSelect.value = poe;
      const noteInput = document.createElement("input");
      noteInput.type = "text";
      noteInput.placeholder = "验证说明 / 误报原因（verified 需要说明或证据）";
      noteInput.value = finding.verification_note || "";
      const evidenceInput = document.createElement("input");
      evidenceInput.type = "text";
      evidenceInput.placeholder = "证据 id（逗号分隔，可选）";
      evidenceInput.value = (finding.evidence_ids ?? []).join(", ");
      const editorActions = el("div", "form-actions");
      const saveBtn = el("button", "primary", "保存验证结果");
      saveBtn.type = "button";
      coverActions(editorActions, saveBtn);
      editor.append(
        labeled("验证状态", statusSelect),
        labeled("POE 等级", poeSelect),
        labeled("说明", noteInput),
        labeled("证据 id", evidenceInput),
        editorActions,
      );
      const historyBox = el("div", "hint");
      historyBox.hidden = true;
      main.append(editor, historyBox);

      reviewBtn.addEventListener("click", () => {
        editor.hidden = !editor.hidden;
      });
      saveBtn.addEventListener("click", async () => {
        try {
          await api.updateFindingVerification(finding.id, {
            status: statusSelect.value,
            poe_level: poeSelect.value,
            note: noteInput.value,
            evidence_ids: evidenceInput.value
              .split(",")
              .map((item) => item.trim())
              .filter(Boolean),
          });
          showNotice(findingNotice, "ok", "已验证结果已保存。");
          await refresh();
        } catch (error) {
          showNotice(findingNotice, "bad", describeError(error));
        }
      });
      retestBtn.addEventListener("click", async () => {
        try {
          const payload = await api.retestFinding(finding.id, {
            instruction: noteInput.value.trim() || undefined,
          });
          showNotice(findingNotice, "ok", `已创建重测任务 ${payload.task?.id ?? ""}`);
          await refresh();
        } catch (error) {
          showNotice(findingNotice, "bad", describeError(error));
        }
      });
      historyBtn.addEventListener("click", async () => {
        if (!historyBox.hidden) {
          historyBox.hidden = true;
          return;
        }
        try {
          const payload = await api.findingVerifications(finding.id);
          const rows = (payload.verifications ?? []).map(
            (item) =>
              `${formatDateTime(item.created_at)} · ${item.action} · ${item.from_status || "-"}→${item.to_status}${item.poe_level ? ` · ${item.poe_level}` : ""}${item.note ? ` · ${item.note}` : ""}`,
          );
          historyBox.textContent = rows.length > 0 ? rows.join("\n") : "（暂无验证历史）";
          historyBox.style.whiteSpace = "pre-wrap";
          historyBox.hidden = false;
        } catch (error) {
          showNotice(findingNotice, "bad", describeError(error));
        }
      });
      row.append(main);
      findingList.append(row);
    }
  }

  function labeled(caption, input) {
    const label = el("label", "field");
    label.append(el("span", null, caption), input);
    return label;
  }

  function coverActions(container, ...buttons) {
    container.append(...buttons);
  }

  function renderBoard() {
    const board = state.board;
    if (!board) return;
    const run = board.run;
    runInfo.textContent = run
      ? `当前运行：${run.id} · ${run.status}${run.goal ? ` · ${run.goal}` : ""}${run.started_at ? ` · 开始 ${formatDateTime(run.started_at)}` : ""}`
      : "当前没有活动运行";
    renderAgents(board);
    renderSubagents(board);
    renderTasks(board);
    renderFindings(board);
  }

  async function refresh() {
    if (!state.sessionId) {
      boardGrid.textContent = "";
      showNotice(boardNotice, "bad", "请先在工作台创建一个会话");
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
      const payload = await api.listSessions();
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
      showNotice(findingNotice, "ok", "已共享关键情报");
      await refresh();
    } catch (error) {
      showNotice(findingNotice, "bad", describeError(error));
    }
  });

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
