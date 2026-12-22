/* 数据通道独立页（#/channel 或 #/channel/:sessionId）：
 * 选会话（不用手敲 id）→ 按通道/kind 过滤或全文搜索 → 导出当前列表。 */

import { api } from "../api.js";
import { button, el, select, textInput } from "../dom.js";
import { describeError, formatDateTime, formatTime, preparePage } from "./ui.js";

const CHANNELS = [
  { value: "", label: "全部通道" },
  { value: "plan", label: "plan 计划" },
  { value: "execution", label: "execution 执行" },
  { value: "eval", label: "eval 评估" },
  { value: "context", label: "context 压缩" },
  { value: "system", label: "system 系统" },
];

export function mountChannelPage(root, options) {
  const view = { messages: [], sessionId: options.sessionId || null, sessions: [], hint: "", searching: false };

  const container = preparePage(
    root,
    "数据通道",
    "服务端已落库的通道消息（与 SSE 同一份数据）。选一个会话后按通道/kind 过滤，或全文搜索（LIKE，最近 2 万条里匹配）；事件的 run_id 可点进运行回放。",
  );

  const card = el("section", "card");
  const title = el("h3", null, "通道消息");
  const hintLine = el("div", "hint");

  const filterRow = el("div", "form-actions");
  const sessionSelect = select([{ value: "", label: "加载会话中…" }]);
  sessionSelect.title = "选择要查看的会话";
  const channelSelect = select(CHANNELS);
  const kindInput = textInput({ placeholder: "kind（如 approval.requested）" });
  const reloadButton = button("加载", { });
  filterRow.append(sessionSelect, channelSelect, kindInput, reloadButton);

  const searchRow = el("div", "form-actions");
  const searchInput = textInput({ placeholder: "全文搜索（payload 文本 / kind / actor）" });
  const searchButton = button("搜索");
  const exportButton = button("导出当前列表 (JSON)");
  searchRow.append(searchInput, searchButton, exportButton);

  const hint = el("div", "hint");
  const listBox = el("div");
  card.append(title, hintLine, filterRow, searchRow, hint, listBox);
  container.append(card);

  function setHint(text) {
    view.hint = text || "";
    hint.textContent = view.hint;
  }

  function render() {
    listBox.textContent = "";
    if (view.messages.length === 0) {
      const empty = el("div", "empty", view.searching ? "没有匹配的消息" : "还没有通道消息");
      listBox.append(empty);
      return;
    }
    for (const message of view.messages) {
      const row = el("div", "tool-card");
      const head = el("div", "tool-head");
      const seq = el("span", "tag", `#${message.seq}`);
      const at = message.ts ?? message.created_at;
      const time = el("span", "time", formatTime(at));
      time.title = formatDateTime(at);
      const kind = el("strong", null, `${message.channel}.${message.kind}`);
      const actor = el("span", "badge", message.actor);
      head.append(seq, time, kind, actor);
      if (message.run_id) {
        const run = el("a", "tag", message.run_id);
        run.href = `#/replay/${encodeURIComponent(message.run_id)}`;
        run.title = "打开这次运行的回放";
        head.append(run);
      }
      const payload = el("pre", null, JSON.stringify(message.payload ?? {}, null, 2));
      row.append(head, payload);
      listBox.append(row);
    }
  }

  async function load() {
    if (!view.sessionId) {
      setHint("还没有会话：请先在「工作台」新建会话并发送消息");
      listBox.textContent = "";
      return;
    }
    view.searching = false;
    try {
      const params = { limit: 300 };
      if (channelSelect.value) {
        params.channel = channelSelect.value;
      }
      if (kindInput.value.trim()) {
        params.kind = kindInput.value.trim();
      }
      const payload = await api.channel(view.sessionId, params);
      view.messages = payload.messages ?? [];
      setHint(`会话 ${view.sessionId} · 共 ${view.messages.length} 条`);
      render();
    } catch (error) {
      setHint(describeError(error));
    }
  }

  async function search() {
    const query = searchInput.value.trim();
    if (!query) {
      setHint("请输入搜索关键词");
      return;
    }
    view.searching = true;
    try {
      const payload = await api.channelSearch(query, view.sessionId, 200);
      view.messages = payload.messages ?? [];
      setHint(`搜索「${query}」命中 ${view.messages.length} 条`);
      render();
    } catch (error) {
      setHint(describeError(error));
    }
  }

  function renderSessions() {
    sessionSelect.textContent = "";
    if (view.sessions.length === 0) {
      const option = document.createElement("option");
      option.value = view.sessionId || "";
      option.textContent = view.sessionId ? view.sessionId : "（还没有会话）";
      sessionSelect.append(option);
      return;
    }
    for (const session of view.sessions) {
      const option = document.createElement("option");
      option.value = session.id;
      option.textContent = `${session.title || session.id}（${session.id}）`;
      sessionSelect.append(option);
    }
    if (view.sessionId) {
      sessionSelect.value = view.sessionId;
    } else {
      view.sessionId = view.sessions[0].id;
      sessionSelect.value = view.sessionId;
    }
  }

  async function loadSessions() {
    try {
      const payload = await api.listSessions();
      view.sessions = payload.sessions ?? [];
      if (view.sessionId && !view.sessions.some((session) => session.id === view.sessionId)) {
        view.sessions.unshift({ id: view.sessionId, title: view.sessionId });
      }
      renderSessions();
      title.textContent = view.sessionId ? `通道消息 · ${view.sessionId}` : "通道消息";
      await load();
    } catch (error) {
      setHint(describeError(error));
    }
  }

  sessionSelect.addEventListener("change", () => {
    view.sessionId = sessionSelect.value || null;
    title.textContent = view.sessionId ? `通道消息 · ${view.sessionId}` : "通道消息";
    load();
  });
  reloadButton.addEventListener("click", load);
  searchButton.addEventListener("click", search);
  searchInput.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      search();
    }
  });
  exportButton.addEventListener("click", () => {
    const blob = new Blob([JSON.stringify(view.messages, null, 2)], { type: "application/json" });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = `channel-${view.sessionId ?? "all"}.json`;
    link.click();
    URL.revokeObjectURL(url);
  });

  hintLine.textContent = "加载最近 300 条；搜索在最近 2 万条里做全文匹配。";
  loadSessions();
  return () => {};
}
