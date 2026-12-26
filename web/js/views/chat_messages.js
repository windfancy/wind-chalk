/* 工作台消息流渲染（从 chat.js 拆出）：气泡 / 流式增量 / 工具卡片 / 审批卡片 / 提问卡片。
 * 由 `createMessageView({ view, messageList, setHint })` 持有 view 与消息容器，返回 `{ renderMessages, answerQuestion }`。 */

import { api } from "../api.js";
import { renderMarkdown } from "../markdown.js";
import { formatDateTime, formatTime } from "./ui.js";
import { progressPanel } from "./chat_progress.js";

export function createMessageView({ view, messageList, setHint }) {
  function renderMessages() {
    messageList.textContent = "";
    const fragment = document.createDocumentFragment();
    // 长会话渲染上限（M6 打磨）：只渲染最近 400 条消息，避免卡顿。
    const MAX_RENDERED = 400;
    const truncatedCount = Math.max(0, view.messages.length - MAX_RENDERED);
    const shownMessages = truncatedCount > 0 ? view.messages.slice(-MAX_RENDERED) : view.messages;
    if (truncatedCount > 0) {
      const note = document.createElement("div");
      note.className = "hint";
      note.textContent = `仅渲染最近 ${MAX_RENDERED} 条消息（更早的 ${truncatedCount} 条已省略，可在通道页查看）`;
      fragment.append(note);
    }

    for (const message of shownMessages) {
      const role = message.role;
      if (role === "tool") {
        continue; // 工具结果在工具卡片里展示
      }
      const text = message.content?.text ?? "";
      if (message.content?.kind === "run_report" && message.content?.report) {
        fragment.append(runReportCard(message.content.report, message));
        continue;
      }
      if (role === "assistant" && text.trim() === "" && (message.content?.tool_calls?.length ?? 0) > 0) {
        continue; // 纯工具调用的助手消息不单独气泡
      }
      const bubble = document.createElement("div");
      bubble.className = `msg ${role}`;
      const meta = document.createElement("span");
      meta.className = "meta";
      const at = message.created_at ?? message.ts;
      meta.textContent = `${role === "user" ? "你" : message.model || "assistant"}${at ? ` · ${formatTime(at)}` : ""}`;
      if (at) meta.title = formatDateTime(at);
      bubble.append(meta);
      if (role === "user") {
        bubble.append(document.createTextNode(text));
      } else {
        bubble.append(renderMarkdown(text));
      }
      fragment.append(bubble);
    }

    if (view.streaming.thinking) {
      const thinking = document.createElement("div");
      thinking.className = "msg thinking";
      thinking.textContent = view.streaming.thinking;
      fragment.append(thinking);
    }
    if (view.streaming.text) {
      const bubble = document.createElement("div");
      bubble.className = "msg assistant streaming";
      bubble.append(renderMarkdown(view.streaming.text));
      fragment.append(bubble);
    }

    for (const call of view.toolCalls) {
      fragment.append(toolCard(call));
    }

    if (view.progress.length > 0 || view.runFeedback) {
      fragment.append(progressPanel(view));
    }

    for (const approval of view.approvals) {
      fragment.append(approvalCard(approval));
    }

    for (const question of view.questions) {
      fragment.append(questionCard(question));
    }

    if (view.messages.length === 0 && !view.streaming.text && view.progress.length === 0 && !view.runFeedback) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = view.sessionId ? "还没有消息，发一条开始吧" : "先在左侧新建或选择一个会话";
      fragment.append(empty);
    }

    messageList.append(fragment);
    messageList.scrollTop = messageList.scrollHeight;
  }

  function approvalCard(approval) {
    const card = document.createElement("div");
    card.className = "approval-card";
    const head = document.createElement("div");
    head.className = "tool-head";
    const name = document.createElement("strong");
    name.textContent = `需要审批：${approval.tool_name}`;
    const risk = document.createElement("span");
    risk.className = "badge";
    risk.textContent = approval.risk || "unknown";
    const rule = document.createElement("span");
    rule.className = "tag";
    rule.textContent = approval.rule_hit ? `规则 ${approval.rule_hit}` : "风险上限";
    head.append(name, risk, rule);

    // 完整参数（不是摘要）：审批人必须看到将执行的全部内容
    const args = document.createElement("pre");
    args.textContent = JSON.stringify(approval.args ?? {}, null, 2);

    const hash = document.createElement("div");
    hash.className = "hint";
    hash.textContent = `args_hash ${approval.args_hash} · 作用域 ${approval.scope_key}`;

    const row = document.createElement("div");
    row.className = "composer-actions";
    const buttons = [
      ["allow_once", "仅本次允许", "primary"],
      ["allow_session", "本会话同类允许"],
      ["deny", "拒绝"],
    ];
    for (const [decision, label, className] of buttons) {
      const button = document.createElement("button");
      button.textContent = label;
      if (className) {
        button.className = className;
      }
      button.addEventListener("click", async () => {
        button.disabled = true;
        try {
          // 回显挂起时的 args_hash：服务端发现参数变过会直接拒（409）
          await api.decideApproval(approval.approval_id, decision, approval.args_hash);
          view.approvals = view.approvals.filter((item) => item.approval_id !== approval.approval_id);
          setHint(`已审批：${decision}`);
          renderMessages();
        } catch (error) {
          setHint(error.message);
          button.disabled = false;
        }
      });
      row.append(button);
    }

    card.append(head, args, hash, row);
    return card;
  }

  function questionCard(question) {
    const card = document.createElement("div");
    card.className = "approval-card question-card";
    const head = document.createElement("div");
    head.className = "tool-head";
    const label = document.createElement("strong");
    label.textContent = "助手需要你的回答";
    const tag = document.createElement("span");
    tag.className = "tag";
    tag.textContent = question.question_id;
    head.append(label, tag);

    const prompt = question.prompt ?? {};
    const text = document.createElement("div");
    text.textContent = prompt.question ?? JSON.stringify(prompt);
    card.append(head, text);

    const row = document.createElement("div");
    row.className = "composer-actions";
    const options = Array.isArray(prompt.options) ? prompt.options : [];
    for (const option of options) {
      const button = document.createElement("button");
      button.textContent = option;
      button.className = "primary";
      button.addEventListener("click", () => answerQuestion(question, option));
      row.append(button);
    }
    card.append(row);

    const freeForm = document.createElement("div");
    freeForm.className = "composer-actions";
    const input = document.createElement("input");
    input.type = "text";
    input.placeholder = options.length > 0 ? "或输入你自己的回答" : "输入回答";
    const submit = document.createElement("button");
    submit.textContent = "回答";
    submit.addEventListener("click", () => {
      if (input.value.trim()) {
        answerQuestion(question, input.value.trim());
      }
    });
    input.addEventListener("keydown", (event) => {
      if (event.key === "Enter" && input.value.trim()) {
        answerQuestion(question, input.value.trim());
      }
    });
    freeForm.append(input, submit);
    card.append(freeForm);
    return card;
  }

  async function answerQuestion(question, answer) {
    try {
      await api.answerQuestion(question.question_id, answer);
      view.questions = view.questions.filter(
        (item) => item.question_id !== question.question_id,
      );
      setHint("已回答");
      renderMessages();
    } catch (error) {
      setHint(error.message);
    }
  }

  function toolCard(call) {
    const card = document.createElement("div");
    card.className = "tool-card";
    const head = document.createElement("div");
    head.className = "tool-head";
    const name = document.createElement("strong");
    name.textContent = call.name;
    const status = document.createElement("span");
    status.className = `badge ${call.status}`;
    status.textContent = call.status;
    const risk = document.createElement("span");
    risk.className = "badge";
    risk.textContent = call.risk || "unknown";
    const duration = document.createElement("span");
    duration.className = "tag";
    duration.textContent = call.duration_ms != null ? `${call.duration_ms} ms` : "";
    const timeSpan = document.createElement("span");
    timeSpan.className = "time";
    timeSpan.textContent = call.at ? formatTime(call.at) : "";
    if (call.at) timeSpan.title = formatDateTime(call.at);
    head.append(name, status, risk, duration, timeSpan);
    card.append(head);
    if (call.summary) {
      const pre = document.createElement("pre");
      pre.textContent = call.summary;
      card.append(pre);
    }
    return card;
  }

  function runReportCard(report, message) {
    const card = document.createElement("div");
    card.className = "report-card";
    const ok = report.outcome === "completed";
    const head = document.createElement("div");
    head.className = "report-head";
    const title = document.createElement("strong");
    title.textContent = report.regenerated ? "补生成完成报告" : "完成报告";
    const badge = document.createElement("span");
    badge.className = `badge ${ok ? "ok" : "bad"}`;
    badge.textContent = ok ? "运行完成" : `未成功 · ${report.outcome || "failed"}`;
    const at = message.created_at ?? message.ts;
    const time = document.createElement("span");
    time.className = "time";
    time.textContent = at ? formatDateTime(at) : "";
    head.append(title, badge, time);
    card.append(head);

    const conclusion = document.createElement("div");
    conclusion.className = "report-conclusion";
    conclusion.textContent = report.conclusion || "运行已结束";
    card.append(conclusion);

    if (report.objective) {
      card.append(elText("hint", `目标：${report.objective}`));
    }
    const usage = report.usage ?? {};
    const plan = report.plan ?? {};
    const stats = [
      `轮次 ${report.turns ?? 0}`,
      `耗时 ${((report.duration_ms ?? 0) / 1000).toFixed(1)}s`,
      `tokens ${usage.total ?? 0}（入 ${usage.input ?? 0} / 出 ${usage.output ?? 0}）`,
      `任务 ${plan.done ?? 0}/${plan.total ?? 0} 完成${plan.failed ? ` · ${plan.failed} 失败` : ""}${plan.skipped ? ` · ${plan.skipped} 跳过` : ""}`,
    ];
    card.append(elText("hint", stats.join(" · ")));

    if (report.error) {
      card.append(elText("task-review", `错误：${report.error}`));
    }
    if (Array.isArray(report.facts) && report.facts.length > 0) {
      card.append(elText("report-section-title", `关键事实 / 发现（${report.facts.length}）`));
      const list = document.createElement("div");
      list.className = "rule-list";
      const kindLabels = { fact: "已确认", negative: "已否定", finding: "发现" };
      for (const fact of report.facts) {
        const row = document.createElement("div");
        row.className = "rule-row";
        row.append(elText("badge", kindLabels[fact.kind] ?? fact.kind));
        const detail = elText("rule-detail", fact.content);
        row.append(detail);
        const meta = [
          fact.node_key ? `节点 ${fact.node_key}` : null,
          fact.asset_ids?.length ? `资产 ${fact.asset_ids.join(",")}` : null,
        ].filter(Boolean).join(" · ");
        if (meta) row.append(elText("hint", meta));
        list.append(row);
      }
      card.append(list);
    }
    if (Array.isArray(report.tasks) && report.tasks.length > 0) {
      card.append(elText("report-section-title", "任务状态"));
      const chips = document.createElement("div");
      chips.className = "report-chips";
      for (const task of report.tasks) {
        chips.append(elText(`badge status-badge-${task.status}`, `${task.title} · ${task.status}`));
      }
      card.append(chips);
    }
    if (Array.isArray(report.evidence_ids) && report.evidence_ids.length > 0) {
      card.append(elText("report-section-title", `证据（${report.evidence_ids.length}）`));
      const chips = document.createElement("div");
      chips.className = "report-chips";
      for (const id of report.evidence_ids) {
        const link = document.createElement("a");
        link.className = "evidence-chip";
        link.href = `/api/evidence/${encodeURIComponent(id)}/raw`;
        link.target = "_blank";
        link.rel = "noopener";
        link.textContent = id;
        chips.append(link);
      }
      card.append(chips);
    }
    if (Array.isArray(report.suggestions) && report.suggestions.length > 0) {
      card.append(elText("report-section-title", "后续建议"));
      const ul = document.createElement("ul");
      ul.className = "report-suggestions";
      for (const text of report.suggestions) {
        const li = document.createElement("li");
        li.textContent = text;
        ul.append(li);
      }
      card.append(ul);
    }
    const links = document.createElement("div");
    links.className = "composer-actions";
    const sid = view.sessionId ? encodeURIComponent(view.sessionId) : "";
    const navLinks = [
      ["计划/证据", sid ? `#/plan/${sid}` : "#/"],
      ["任务白板", sid ? `#/tasks/${sid}` : "#/tasks"],
      ["资产—事实关系图", sid ? `#/plan/${sid}` : "#/assets"],
      ["审批工作台", "#/review"],
    ];
    if (report.run_id && report.run_id !== "-") {
      navLinks.push(["运行回放", `#/replay/${encodeURIComponent(report.run_id)}`]);
    }
    for (const [label, href] of navLinks) {
      const link = document.createElement("a");
      link.textContent = label;
      link.href = href;
      links.append(link);
    }
    card.append(links);
    return card;
  }

  function elText(className, text) {
    const node = document.createElement("div");
    node.className = className;
    node.textContent = text;
    return node;
  }

  return { renderMessages, answerQuestion };
}
