/* 工作台：会话列表 + 对话流（流式增量）+ 工具卡片 + 数据通道抽屉。 */

import { api } from "../api.js";
import { renderMarkdown } from "../markdown.js";
import { SessionStream } from "../sse.js";
import { createChannelPanel } from "./channel.js";
import { pickServerPath, el, formatDateTime, formatTime } from "./ui.js";

export function mountChat(root, options) {
  const view = {
    sessionId: options.sessionId,
    sessions: [],
    messages: [],
    toolCalls: [],
    streaming: { active: false, turn: -1, text: "", thinking: "" },
    running: false,
    approvals: [],
    questions: [],
    pendingFiles: [],
    spentTokens: 0,
    budgetTokens: 0,
    stream: null,
    lastRunId: null,
    sessionCwd: null,
    hint: "",
    progress: [],
    runFeedback: null,
  };

  root.textContent = "";
  const workspace = document.createElement("div");
  workspace.className = "workspace";

  // ---------------- 侧栏：会话列表 ----------------
  const sidebar = document.createElement("aside");
  sidebar.className = "sidebar";
  const sidebarHead = document.createElement("div");
  sidebarHead.className = "sidebar-head";
  const newButton = document.createElement("button");
  newButton.textContent = "＋ 新建会话";
  newButton.className = "primary";
  sidebarHead.append(newButton);
  // 工作空间目录（= 项目目录）：新建会话时使用；用系统对话框选择，记住上次选择
  let currentWorkdir = "";
  try {
    currentWorkdir = localStorage.getItem("wc.workdir") || "";
  } catch {
    // 忽略
  }
  const workdirRow = document.createElement("div");
  workdirRow.className = "workspace-pick";
  workdirRow.append(el("span", "hint", "工作空间目录（项目目录）"));
  const workdirButton = el("button");
  workdirButton.type = "button";
  workdirButton.className = "workspace-button";
  const clearWorkdir = el("button", null, "清除");
  clearWorkdir.type = "button";
  function renderWorkdir() {
    workdirButton.textContent = currentWorkdir || "选择工作空间目录…";
    workdirButton.title = currentWorkdir
      ? `${currentWorkdir}（点击重新选择；新建会话生效）`
      : "新建会话的工作空间目录（点击用系统对话框选择）";
    clearWorkdir.hidden = !currentWorkdir;
  }
  workdirButton.addEventListener("click", async () => {
    const picked = await pickServerPath({
      kind: "dir",
      title: "选择工作空间（项目）目录",
    });
    if (!picked) return;
    currentWorkdir = picked;
    try {
      localStorage.setItem("wc.workdir", picked);
    } catch {
      // 忽略
    }
    renderWorkdir();
  });
  clearWorkdir.addEventListener("click", () => {
    currentWorkdir = "";
    try {
      localStorage.removeItem("wc.workdir");
    } catch {
      // 忽略
    }
    renderWorkdir();
  });
  const workdirButtons = el("div", "composer-actions");
  workdirButtons.append(workdirButton, clearWorkdir);
  workdirRow.append(workdirButtons);
  renderWorkdir();
  const sessionList = document.createElement("ul");
  sessionList.className = "sessions";
  sidebar.append(sidebarHead, workdirRow, sessionList);

  // ---------------- 主区：对话 ----------------
  const chat = document.createElement("section");
  chat.className = "chat";

  const chatHead = document.createElement("div");
  chatHead.className = "chat-head";
  const title = document.createElement("h2");
  title.textContent = "未选择会话";
  const runBadge = document.createElement("span");
  runBadge.className = "badge";
  runBadge.textContent = "空闲";
  const budgetBadge = document.createElement("span");
  budgetBadge.className = "tag";
  budgetBadge.title = "本会话已消耗 tokens / 预算上限";
  budgetBadge.hidden = true;
  const cancelButton = document.createElement("button");
  cancelButton.textContent = "停止";
  cancelButton.disabled = true;
  const planLink = document.createElement("a");
  planLink.textContent = "计划/证据";
  planLink.href = "#/";
  planLink.title = "看计划节点、验收记录与证据";
  const channelLink = document.createElement("a");
  channelLink.textContent = "通道";
  channelLink.href = "#/";
  channelLink.title = "独立的通道面板（筛选 / 搜索 / 导出）";
  const boardLink = document.createElement("a");
  boardLink.textContent = "任务白板";
  boardLink.href = "#/tasks";
  boardLink.title = "任务白板：任务下发 / 状态 / 验收 + 多智能体监测";
  const replayLink = document.createElement("a");
  replayLink.textContent = "回放";
  replayLink.href = "#/";
  replayLink.hidden = true;
  replayLink.title = "回放本次运行的事件时间线";
  const cwdButton = document.createElement("button");
  cwdButton.type = "button";
  cwdButton.textContent = "工作目录";
  cwdButton.title = "查看 / 修改本会话的工作目录";
  chatHead.append(title, runBadge, budgetBadge, cwdButton, cancelButton, planLink, boardLink, channelLink, replayLink);

  const messageList = document.createElement("div");
  messageList.className = "messages";

  // 信任门提示（§5.1）：工作空间目录（项目目录）有可执行配置但未信任时常驻。
  const trustBanner = document.createElement("div");
  trustBanner.className = "notice bad";
  trustBanner.hidden = true;
  // 本会话附件列表（可下载原件）。
  const attachmentStrip = document.createElement("div");
  attachmentStrip.className = "hint";
  attachmentStrip.hidden = true;

  const composer = document.createElement("div");
  composer.className = "composer";
  const input = document.createElement("textarea");
  input.placeholder = "描述你的任务（Ctrl+Enter 发送；运行中发送会变成插话 steer）";
  const actions = document.createElement("div");
  actions.className = "composer-actions";
  const hint = document.createElement("span");
  hint.className = "hint";
  const fileInput = document.createElement("input");
  fileInput.type = "file";
  fileInput.multiple = true;
  fileInput.hidden = true;
  const attachButton = document.createElement("button");
  attachButton.type = "button";
  attachButton.textContent = "附件";
  attachButton.title = "添加图片 / 文本附件（≤10 MiB）";
  const followupButton = document.createElement("button");
  followupButton.type = "button";
  followupButton.textContent = "跟进";
  followupButton.title = "当前运行结束后自动发送（followup）";
  followupButton.disabled = true;
  const sendButton = document.createElement("button");
  sendButton.textContent = "发送";
  sendButton.className = "primary";
  actions.append(hint, attachButton, fileInput, followupButton, sendButton);
  composer.append(input, actions);

  const channelPanel = createChannelPanel();

  chat.append(chatHead, trustBanner, attachmentStrip, messageList, composer, channelPanel.element);
  workspace.append(sidebar, chat);
  root.append(workspace);

  // ---------------- 渲染 ----------------
  function renderSessions() {
    sessionList.textContent = "";
    if (view.sessions.length === 0) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = "还没有会话";
      sessionList.append(empty);
      return;
    }
    for (const session of view.sessions) {
      const item = document.createElement("li");
      if (session.id === view.sessionId) {
        item.classList.add("active");
      }
      const label = document.createElement("span");
      label.className = "title";
      label.textContent = session.title || session.id;
      label.title = session.id;
      item.append(label);
      if (session.running) {
        const badge = document.createElement("span");
        badge.className = "badge running";
        badge.textContent = "运行中";
        item.append(badge);
      }
      const rename = document.createElement("button");
      rename.textContent = "✎";
      rename.title = "重命名会话";
      rename.addEventListener("click", async (event) => {
        event.stopPropagation();
        const next = window.prompt("会话标题", session.title || "");
        if (next === null || !next.trim()) {
          return;
        }
        try {
          await api.renameSession(session.id, next.trim());
          await refreshSessions();
          if (session.id === view.sessionId) {
            title.textContent = next.trim();
          }
        } catch (error) {
          setHint(error.message);
        }
      });
      item.append(rename);
      const remove = document.createElement("button");
      remove.textContent = "×";
      remove.title = "删除会话";
      remove.addEventListener("click", async (event) => {
        event.stopPropagation();
        try {
          await api.deleteSession(session.id);
          if (session.id === view.sessionId) {
            options.onSessionChange(null);
          } else {
            await refreshSessions();
          }
        } catch (error) {
          setHint(error.message);
        }
      });
      item.append(remove);
      item.addEventListener("click", () => options.onSessionChange(session.id));
      sessionList.append(item);
    }
  }

  function renderRunState() {
    runBadge.textContent = view.running ? "运行中" : "空闲";
    runBadge.classList.toggle("running", view.running);
    cancelButton.disabled = !view.running;
    followupButton.disabled = !view.running;
    sendButton.textContent = view.running ? "插话" : "发送";
  }

  function renderAttachments() {
    attachmentStrip.textContent = "";
    if (!view.attachments || view.attachments.length === 0) {
      attachmentStrip.hidden = true;
      return;
    }
    attachmentStrip.hidden = false;
    const label = document.createElement("span");
    label.textContent = "附件：";
    attachmentStrip.append(label);
    for (const attachment of view.attachments) {
      const link = document.createElement("a");
      link.href = `/api/attachments/${encodeURIComponent(attachment.id)}/raw`;
      link.target = "_blank";
      link.rel = "noopener";
      link.textContent = `${attachment.name}（${attachment.bytes} B）`;
      link.title = attachment.mime;
      attachmentStrip.append(link, document.createTextNode("  "));
    }
  }

  function channelTopic(message) {
    const channel = message.channel ?? "";
    const kind = message.kind ?? "";
    if (!channel || !kind || kind.startsWith(`${channel}.`)) {
      return kind;
    }
    return `${channel}.${kind}`;
  }

  function pushProgress(ts, level, text) {
    if (!text) return;
    view.progress.push({ ts: ts ?? Date.now(), level: level || "info", text });
    if (view.progress.length > 60) {
      view.progress.splice(0, view.progress.length - 60);
    }
  }

  function describeProgress(topic, payload) {
    const clip = (text, max = 220) => {
      const clean = String(text ?? "").replace(/\s+/g, " ").trim();
      return clean.length > max ? `${clean.slice(0, max)}…` : clean;
    };
    switch (topic) {
      case "plan.revised": {
        const nodes = Array.isArray(payload.nodes) ? payload.nodes.length : 0;
        return {
          level: "info",
          text: `计划：${clip(payload.objective, 80)}（${nodes} 个节点${payload.reason ? `，${clip(payload.reason, 60)}` : ""}）`,
        };
      }
      case "plan.task.status": {
        const status = payload.status ?? "unknown";
        const labels = {
          pending: "待执行",
          dispatched: "已下发",
          in_progress: "执行中",
          running: "执行中",
          review: "待验收",
          done: "已完成",
          rejected: "已驳回",
          failed: "失败",
          skipped: "已跳过",
        };
        const verdict = payload.verdict?.reason ? ` — ${clip(payload.verdict.reason, 160)}` : "";
        const reason = payload.reason ? `（${clip(payload.reason, 80)}）` : "";
        return {
          level: status === "failed" || status === "rejected" ? "bad" : status === "done" ? "ok" : "info",
          text: `节点 ${payload.task_id ?? "?"} → ${labels[status] ?? status}${reason}${verdict}`,
        };
      }
      case "execution.subagent.spawned": {
        return {
          level: "info",
          text: `已派生子代理 ${payload.subagent_id ?? payload.id ?? "?"}${payload.task_id ? `（任务 ${payload.task_id}）` : ""}${payload.instruction ? `：${clip(payload.instruction, 90)}` : ""}`,
        };
      }
      case "execution.subagent.status": {
        return {
          level: payload.status === "failed" || payload.status === "cancelled" ? "bad" : "info",
          text: `子代理 ${payload.subagent_id ?? payload.id ?? "?"}：${payload.status ?? "状态更新"}`,
        };
      }
      case "execution.subagent.finished": {
        const summary = payload.result_summary ? ` — ${clip(payload.result_summary, 160)}` : "";
        return {
          level: payload.status === "done" || payload.status === "completed" ? "ok" : "bad",
          text: `子代理 ${payload.subagent_id ?? payload.id ?? "?"} 结束：${payload.status ?? "?"}${summary}`,
        };
      }
      case "eval.evaluation.result": {
        const reason = payload.reason ? ` — ${clip(payload.reason, 220)}` : "";
        return {
          level: payload.passed ? "ok" : "bad",
          text: `验收 ${payload.task_id ?? payload.criterion_id ?? "?"}：${payload.passed ? "通过" : "未通过"}${reason}`,
        };
      }
      case "eval.feedback": {
        return {
          level: "warn",
          text: `评估反馈：${clip(payload.text ?? "", 260)}`,
        };
      }
      case "eval.goal.outcome": {
        const outcome = payload.outcome ?? payload.status ?? "unknown";
        const met = outcome === "met";
        const failed = Array.isArray(payload.failed_nodes) && payload.failed_nodes.length > 0
          ? `（失败节点：${payload.failed_nodes.join("、")}）`
          : "";
        return {
          level: met ? "ok" : "bad",
          text: `目标结果：${met ? "达成" : "未达成"}${failed}`,
        };
      }
      case "system.done": {
        const outcome = payload.outcome ?? payload.status ?? "completed";
        if (outcome === "completed" && !payload.error) {
          return { level: "ok", text: "运行完成" };
        }
        return {
          level: "bad",
          text: `运行未成功（${outcome}）${payload.error ? `：${clip(payload.error, 300)}` : ""}`,
        };
      }
      case "system.notice": {
        const level = payload.level === "error" ? "bad" : payload.level === "warn" ? "warn" : "info";
        if (level === "info" && ["prompt.resources", "memory.extracted"].includes(payload.code)) {
          return null;
        }
        return { level, text: clip(payload.text ?? payload.code ?? "notice", 260) };
      }
      case "execution.error": {
        return {
          level: "bad",
          text: `执行错误：${clip(payload.message ?? payload.error ?? payload.code ?? "", 260)}`,
        };
      }
      default:
        return null;
    }
  }

  function hydrateProgress(messages) {
    view.progress = [];
    view.runFeedback = null;
    const sorted = [...messages].sort((a, b) => (a.seq ?? 0) - (b.seq ?? 0));
    const runIds = [];
    for (const message of sorted) {
      if (message.run_id && !runIds.includes(message.run_id)) {
        runIds.push(message.run_id);
      }
    }
    const latestRun = runIds[runIds.length - 1] ?? null;
    for (const message of sorted) {
      if (latestRun && message.run_id && message.run_id !== latestRun) {
        continue;
      }
      const topic = channelTopic(message);
      const payload = message.payload ?? {};
      const info = describeProgress(topic, payload);
      if (info) {
        pushProgress(message.ts, info.level, info.text);
      }
      if (topic === "system.done") {
        const outcome = payload.outcome ?? payload.status ?? "completed";
        if ((payload.error || outcome !== "completed") && !payload.subagent_id) {
          view.runFeedback = {
            outcome,
            error: payload.error || "",
            at: message.ts,
          };
        }
      }
    }
  }

  function progressPanel() {
    const box = document.createElement("div");
    box.className = "progress-panel";
    const title = document.createElement("div");
    title.className = "progress-title";
    title.textContent = "执行进度 / 反馈";
    box.append(title);
    for (const item of view.progress.slice(-30)) {
      const row = document.createElement("div");
      row.className = `progress-row ${item.level}`;
      const time = document.createElement("span");
      time.className = "progress-time";
      time.textContent = formatTime(item.ts);
      const body = document.createElement("span");
      body.textContent = item.text;
      row.append(time, body);
      box.append(row);
    }
    if (view.runFeedback) {
      const card = document.createElement("div");
      card.className = "progress-feedback bad";
      card.textContent = `运行未成功（${view.runFeedback.outcome}）：${view.runFeedback.error || "没有错误详情，请查看通道页或日志"}`;
      box.append(card);
    }
    return box;
  }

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

  function renderBudget() {
    if (!view.sessionId) {
      budgetBadge.hidden = true;
      return;
    }
    budgetBadge.hidden = false;
    const spent = Number(view.spentTokens ?? 0);
    const limit = Number(view.budgetTokens ?? 0);
    budgetBadge.textContent =
      limit > 0
        ? `tokens ${spent.toLocaleString()} / ${limit.toLocaleString()}`
        : `tokens ${spent.toLocaleString()}`;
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

  function renderTrustBanner(session) {
    trustBanner.textContent = "";
    if (!session || !session.has_project_config || session.cwd_trusted) {
      trustBanner.hidden = true;
      return;
    }
    trustBanner.hidden = false;
    const text = document.createElement("span");
    text.textContent = `此工作空间目录（项目目录）含可执行配置（.wind-chalk/mcp.json 或 cli-tools.json），尚未信任：加载前必须信任。`;
    const trust = document.createElement("button");
    trust.textContent = "信任此目录";
    trust.addEventListener("click", async () => {
      try {
        await api.putTrust(session.cwd, true);
        setHint(`已信任：${session.cwd}`);
        await loadSession(view.sessionId);
      } catch (error) {
        setHint(error.message);
      }
    });
    trustBanner.append(text, trust);
  }

  async function refreshBudget() {
    if (!view.sessionId) {
      return;
    }
    try {
      const payload = await api.getSession(view.sessionId);
      view.spentTokens = payload.session?.spent_tokens ?? view.spentTokens;
      view.budgetTokens = payload.session?.budget_tokens ?? view.budgetTokens;
      renderBudget();
    } catch {
      // 预算条是辅助信息，取不到就算了
    }
  }

  function setHint(text) {
    view.hint = text || "";
    hint.textContent = view.hint;
  }

  // ---------------- 数据加载 ----------------
  async function refreshSessions() {
    try {
      const payload = await api.listSessions();
      view.sessions = payload.sessions ?? [];
      renderSessions();
    } catch (error) {
      setHint(error.message);
    }
  }

  async function refreshMessages() {
    if (!view.sessionId) {
      view.messages = [];
      renderMessages();
      return;
    }
    try {
      const payload = await api.messages(view.sessionId);
      view.messages = payload.messages ?? [];
      // 已有 assistant/tool 消息说明本轮结束，清掉流式缓冲
      view.streaming = { active: false, turn: -1, text: "", thinking: "" };
      renderMessages();
    } catch (error) {
      setHint(error.message);
    }
  }

  async function loadSession(sessionId) {
    view.sessionId = sessionId;
    planLink.href = sessionId ? `#/plan/${encodeURIComponent(sessionId)}` : "#/";
    boardLink.href = sessionId ? `#/tasks/${encodeURIComponent(sessionId)}` : "#/tasks";
    channelLink.href = sessionId ? `#/channel/${encodeURIComponent(sessionId)}` : "#/";
    view.lastRunId = null;
    replayLink.hidden = true;
    view.messages = [];
    view.toolCalls = [];
    view.approvals = [];
    view.questions = [];
    view.pendingFiles = [];
    view.attachments = [];
    renderAttachments();
    view.streaming = { active: false, turn: -1, text: "", thinking: "" };
    view.running = false;
    view.progress = [];
    view.runFeedback = null;
    channelPanel.clear();
    renderRunState();
    renderMessages();
    renderSessions();

    if (!sessionId) {
      title.textContent = "未选择会话";
      disconnectStream();
      return;
    }

    try {
      const payload = await api.getSession(sessionId);
      const session = payload.session;
      title.textContent = session.title || session.id;
      view.sessionCwd = session.cwd || null;
      cwdButton.textContent = session.cwd
        ? `工作空间: ${String(session.cwd).split(/[\\/]/).filter(Boolean).pop() || session.cwd}`
        : "工作空间: 默认";
      cwdButton.title = session.cwd || "使用服务端默认工作空间目录（可点此用系统对话框选择）";
      view.running = Boolean(session.running);
      view.spentTokens = session.spent_tokens ?? 0;
      view.budgetTokens = session.budget_tokens ?? 0;
      renderBudget();
      renderTrustBanner(session);
      renderRunState();
      await refreshMessages();
      const channel = await api.channel(sessionId, { limit: 300 });
      channelPanel.setAll(channel.messages ?? []);
      hydrateProgress(channel.messages ?? []);
      const pending = await api.approvals(sessionId);
      view.approvals = pending.approvals ?? [];
      const pendingQuestions = await api.questions(sessionId);
      view.questions = pendingQuestions.questions ?? [];
      const attachments = await api.listAttachments(sessionId).catch(() => null);
      view.attachments = attachments?.attachments ?? [];
      renderAttachments();
      renderMessages();
      connectStream();
    } catch (error) {
      setHint(error.message);
    }
  }

  // ---------------- SSE ----------------
  function disconnectStream() {
    if (view.stream) {
      view.stream.close(true);
      view.stream = null;
    }
    options.onConnection?.("closed");
  }

  function connectStream() {
    disconnectStream();
    if (!view.sessionId) {
      return;
    }
    const stream = new SessionStream(view.sessionId, {
      onChannelMessage: handleChannelMessage,
      onDelta: handleDelta,
      onStateChange: (state) => options.onConnection?.(state),
    });
    view.stream = stream;
    stream.start(channelPanel.lastSeq());
  }

  function handleDelta(event) {
    if (event.run_id && !view.running) {
      view.running = true;
      renderRunState();
    }
    if (event.turn !== view.streaming.turn) {
      view.streaming = { active: true, turn: event.turn, text: "", thinking: "" };
    } else {
      view.streaming.active = true;
    }
    if (event.kind === "thinking") {
      view.streaming.thinking += event.delta;
    } else {
      view.streaming.text += event.delta;
    }
    renderMessages();
  }

  function handleChannelMessage(message) {
    channelPanel.append(message);
    const payload = message.payload ?? {};
    const topic = channelTopic(message);
    if (message.run_id && message.run_id !== view.lastRunId) {
      view.lastRunId = message.run_id;
      replayLink.hidden = false;
      replayLink.href = `#/replay/${encodeURIComponent(message.run_id)}`;
    }
    if (topic === "system.run.state" && payload.to === "running" && payload.from !== "running") {
      view.progress = [];
      view.runFeedback = null;
    }
    const progress = describeProgress(topic, payload);
    if (progress) {
      pushProgress(message.ts, progress.level, progress.text);
    }
    switch (topic) {
      case "execution.tool.call": {
        view.toolCalls.push({
          id: payload.tool_call_id,
          name: payload.tool_name,
          risk: payload.risk,
          status: "running",
          summary: "",
          at: message.ts ?? Date.now(),
        });
        renderMessages();
        break;
      }
      case "execution.tool.result": {
        const call = view.toolCalls.find((item) => item.id === payload.tool_call_id);
        if (call) {
          call.status = payload.status ?? "ok";
          call.summary = payload.summary ?? "";
          call.duration_ms = payload.duration_ms;
          call.risk = payload.risk ?? call.risk;
        } else {
          view.toolCalls.push({
            id: payload.tool_call_id,
            name: payload.tool_name,
            risk: payload.risk,
            status: payload.status ?? "ok",
            summary: payload.summary ?? "",
            duration_ms: payload.duration_ms,
            at: message.ts ?? Date.now(),
          });
        }
        renderMessages();
        break;
      }
      case "execution.approval.requested": {
        if (!view.approvals.some((item) => item.approval_id === payload.approval_id)) {
          view.approvals.push(payload);
          renderMessages();
        }
        setHint(`等待审批：${payload.tool_name}`);
        break;
      }
      case "execution.approval.resolved": {
        view.approvals = view.approvals.filter(
          (item) => item.approval_id !== payload.approval_id,
        );
        renderMessages();
        break;
      }
      case "execution.question.asked": {
        if (!view.questions.some((item) => item.question_id === payload.question_id)) {
          view.questions.push(payload);
          renderMessages();
        }
        setHint("等待你的回答");
        break;
      }
      case "execution.question.answered": {
        view.questions = view.questions.filter(
          (item) => item.question_id !== payload.question_id,
        );
        renderMessages();
        break;
      }
      case "system.role.call": {
        // 助手消息已经落库：改为以消息表为准，避免增量拼装与最终内容不一致。
        refreshMessages();
        refreshBudget();
        break;
      }
      case "system.run.state": {
        const state = payload.to;
        view.running = !["completed", "failed", "cancelled", "budget_exhausted", "interrupted", "paused"].includes(state);
        renderRunState();
        renderMessages();
        break;
      }
      case "system.done": {
        view.running = false;
        const outcome = payload.outcome ?? payload.status ?? "completed";
        if ((payload.error || outcome !== "completed") && !payload.subagent_id) {
          view.runFeedback = {
            outcome,
            error: payload.error || "",
            at: message.ts,
          };
        }
        renderRunState();
        renderMessages();
        refreshMessages();
        refreshSessions();
        break;
      }
      case "system.notice": {
        setHint(`${payload.code ?? "notice"}: ${payload.text ?? ""}`);
        renderMessages();
        break;
      }
      case "execution.error": {
        setHint(`${payload.code ?? "error"}: ${payload.message ?? ""}`);
        renderMessages();
        break;
      }
      default:
        if (progress) {
          renderMessages();
        }
        break;
    }
  }

  // ---------------- 交互 ----------------
  newButton.addEventListener("click", async () => {
    try {
      const cwd = currentWorkdir || undefined;
      const payload = await api.createSession(cwd ? { cwd } : {});
      await refreshSessions();
      options.onSessionChange(payload.session.id);
    } catch (error) {
      setHint(error.message);
    }
  });

  cwdButton.addEventListener("click", async () => {
    if (!view.sessionId) {
      setHint("先选择或新建一个会话");
      return;
    }
    const picked = await pickServerPath({
      kind: "dir",
      title: "选择本会话的工作空间（项目）目录",
    });
    if (!picked) return;
    try {
      const payload = await api.updateSessionCwd(view.sessionId, picked);
      view.sessionCwd = payload.session?.cwd ?? null;
      setHint(`工作空间目录：${view.sessionCwd || "默认"}`);
      await loadSession(view.sessionId);
    } catch (error) {
      setHint(error.message);
    }
  });

  attachButton.addEventListener("click", () => fileInput.click());
  followupButton.addEventListener("click", async () => {
    const content = input.value.trim();
    if (!content || !view.sessionId) {
      setHint("请输入要排队跟进的内容");
      return;
    }
    try {
      await api.followup(view.sessionId, content);
      input.value = "";
      setHint("已排队（followup）：本次运行结束后自动发送");
    } catch (error) {
      setHint(error.message);
    }
  });
  fileInput.addEventListener("change", () => {
    view.pendingFiles = Array.from(fileInput.files ?? []);
    fileInput.value = "";
    if (view.pendingFiles.length > 0) {
      setHint(`待上传附件：${view.pendingFiles.map((file) => file.name).join("、")}`);
    }
  });

  async function send() {
    const content = input.value.trim();
    if (!content && view.pendingFiles.length === 0) {
      return;
    }
    if (!view.sessionId) {
      setHint("请先新建或选择一个会话");
      return;
    }
    sendButton.disabled = true;
    try {
      if (view.running) {
        await api.steer(view.sessionId, content);
        setHint("已插入队列（steer）");
      } else {
        // 先上传附件（图片会被服务端替为占位文本，文本类截断嵌入正文）
        const attachmentIds = [];
        for (const file of view.pendingFiles) {
          const uploaded = await api.uploadAttachment(view.sessionId, file);
          attachmentIds.push(uploaded.attachment_id);
        }
        const response = await api.postMessage(view.sessionId, content || "（见附件）", attachmentIds);
        if (response?.run_id) {
          view.lastRunId = response.run_id;
          replayLink.hidden = false;
          replayLink.href = `#/replay/${encodeURIComponent(response.run_id)}`;
        }
        view.running = true;
        view.toolCalls = [];
        view.progress = [];
        view.runFeedback = null;
        view.streaming = { active: true, turn: -1, text: "", thinking: "" };
        renderRunState();
        setHint("");
        const optimistic = view.messages.concat([
          { role: "user", content: { text: content || "（见附件）" } },
        ]);
        view.messages = optimistic;
        view.pendingFiles = [];
        renderMessages();
      }
      input.value = "";
    } catch (error) {
      setHint(error.message);
    } finally {
      sendButton.disabled = false;
      input.focus();
    }
  }

  sendButton.addEventListener("click", send);
  input.addEventListener("keydown", (event) => {
    if ((event.ctrlKey || event.metaKey) && event.key === "Enter") {
      event.preventDefault();
      send();
    }
  });

  cancelButton.addEventListener("click", async () => {
    if (!view.sessionId) {
      return;
    }
    try {
      const payload = await api.cancel(view.sessionId);
      if (!payload.cancelled) {
        setHint("当前没有活动运行可取消");
      }
    } catch (error) {
      setHint(error.message);
    }
  });

  // ---------------- 启动 ----------------
  refreshSessions().then(() => loadSession(view.sessionId));

  if (options.focusChannel) {
    channelPanel.expand();
  }

  return () => {
    disconnectStream();
  };
}
