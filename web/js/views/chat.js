/* 工作台：会话列表 + 对话流（流式增量）+ 工具卡片 + 数据通道抽屉。 */

import { api } from "../api.js";
import { SessionStream } from "../sse.js";
import { createChannelPanel } from "./channel.js";
import {
  channelTopic,
  describeProgress,
  hydrateProgress,
  pushProgress,
} from "./chat_progress.js";
import { createMessageView } from "./chat_messages.js";
import { createSessionSidebar } from "./chat_sidebar.js";
import { el, pickServerPath } from "./ui.js";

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

  // 侧栏（会话列表 + 工作空间目录）与消息流渲染器由独立模块负责
  const sidebarUi = createSessionSidebar({
    view,
    titleEl: title,
    refreshSessions,
    onSessionChange: options.onSessionChange,
    setHint,
  });
  const { renderMessages } = createMessageView({ view, messageList, setHint });
  const renderSessions = sidebarUi.renderSessions;

  chat.append(chatHead, trustBanner, attachmentStrip, messageList, composer, channelPanel.element);
  workspace.append(sidebarUi.element, chat);
  root.append(workspace);

  // ---------------- 渲染 ----------------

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
      hydrateProgress(view, channel.messages ?? []);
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
      pushProgress(view, message.ts, progress.level, progress.text);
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
