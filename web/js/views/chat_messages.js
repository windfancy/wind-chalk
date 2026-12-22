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
      fragment.append(progressPanel());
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

  return { renderMessages, answerQuestion };
}
