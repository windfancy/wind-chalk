/* 任务白板 · 子代理面板（从 board.js 拆出）：派发表单 + 子代理卡片 + 查看过程模态框（含待审批/待回答）。
 * `createSubagentPanel({ state, refresh })` 返回 `{ element, render(board), attachTask(task) }`。 */

import { api } from "../api.js";
import { describeError, el, formatDateTime, showNotice } from "./ui.js";
import { FINDING_KIND_LABELS } from "./board_labels.js";

export function createSubagentPanel({ state, refresh }) {
  // ---------------- 子代理 ----------------
  const subCard = el("section", "card");
  subCard.append(el("h3", null, "子代理（独立子会话并行执行）"));
  subCard.append(
    el(
      "p",
      "hint",
      "子代理共享当前工作空间、任务白板、数据共享（只读看板）与记忆召回；每个子代理有独立子会话（可点「查看过程」看消息流/通道/回放）。父代理可自动/手动派生，也可在此人工派发、纠偏与取消。",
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
  subRoleInput.placeholder = "executor / researcher…";
  subRoleInput.value = "executor";
  const subRoleField = el("label", "field");
  subRoleField.append(el("span", null, "角色"), subRoleInput);
  const subAcceptanceInput = document.createElement("input");
  subAcceptanceInput.type = "text";
  subAcceptanceInput.placeholder = "完成标准（可选）";
  const subAcceptanceField = el("label", "field");
  subAcceptanceField.append(el("span", null, "完成标准"), subAcceptanceInput);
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
      if (sub.status === "running" || sub.status === "queued") {
        const steer = el("button", null, "纠偏");
        steer.type = "button";
        steer.addEventListener("click", async () => {
          const message = window.prompt(`给子代理「${sub.name || id}」的纠偏/补充指令`, "");
          if (!message || !message.trim()) return;
          try {
            await api.steerSubagent(id, message.trim());
            showNotice(subNotice, "ok", `已发送纠偏指令给 ${sub.name || id}`);
          } catch (error) {
            showNotice(subNotice, "bad", describeError(error));
          }
        });
        const cancel = el("button", "danger", "取消");
        cancel.type = "button";
        cancel.addEventListener("click", async () => {
          try {
            await api.cancelSubagent(id);
            backdrop.remove();
            showNotice(subNotice, "ok", `已取消 ${sub.name || id}`);
            await refresh();
          } catch (error) {
            showNotice(subNotice, "bad", describeError(error));
          }
        });
        links.append(steer, cancel);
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
        modal.append(el("h4", null, "关联共享数据"));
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
      const msgList = el("div", "rule-list subagent-msg-list");
      for (const message of messages.slice(-20)) {
        let content = message.content;
        if (typeof content === "string") {
          try {
            content = JSON.parse(content);
          } catch {
            content = { text: message.content };
          }
        }
        const text = content?.text ?? "";
        const calls = (content?.tool_calls ?? [])
          .map((call) => `${call.name ?? "tool"}`)
          .filter(Boolean);
        const parts = [];
        if (text) parts.push(String(text));
        if (calls.length > 0) parts.push(`[工具调用] ${calls.join("、")}`);
        const preview = parts.join(" ") || "（空消息）";
        const row = el("div", "rule-row subagent-msg");
        row.append(
          el("span", "tag", `${message.role}${message.agent_role ? `/${message.agent_role}` : ""}`),
          el("div", "rule-detail", preview.length > 500 ? `${preview.slice(0, 500)}…` : preview),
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
      const capsule = el("div", `subagent-capsule status-${sub.status}`);
      const head = el("div", "task-capsule-head");
      head.append(
        el(
          "span",
          `badge ${sub.status === "running" ? "ok" : sub.status === "failed" ? "bad" : ""}`,
          subagentStatusLabel(sub.status),
        ),
      );
      head.append(el("strong", null, sub.name));
      if (sub.role) head.append(el("span", "tag", sub.role));
      const detail = el("button", "capsule-detail", "详情");
      detail.type = "button";
      detail.addEventListener("click", () => openSubagentDetail(sub.id));
      head.append(detail);
      capsule.append(head);
      const meta = [
        `id=${sub.id}`,
        sub.task_id ? `任务=${sub.task_id}` : null,
        sub.ended_at ? `结束 ${formatDateTime(sub.ended_at)}` : null,
      ]
        .filter(Boolean)
        .join(" · ");
      capsule.append(el("div", "hint", meta));
      subGrid.append(capsule);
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

  return {
    element: subCard,
    render: renderSubagents,
    attachTask(task) {
      spawnTaskId = task.id;
      subTaskHint.textContent = `已关联任务：${task.id}（${task.title}）`;
      subClearTask.hidden = false;
      subTitleInput.value = task.title;
      subAcceptanceInput.value = task.acceptance || "";
      subInstructionInput.value = `完成任务：${task.title}（任务 id ${task.id}）。${task.description ? `\n说明：${task.description}` : ""}${task.acceptance ? `\n完成标准：${task.acceptance}` : ""}\n完成后输出结果概要并正常结束（系统会按执行终态自动落 done/failed）。`;
      subTitleInput.scrollIntoView();
      subTitleInput.focus();
      showNotice(subNotice, "ok", `已把任务「${task.title}」填入子代理派发表单，补全后点「派生子代理」`);
    },
  };
}
