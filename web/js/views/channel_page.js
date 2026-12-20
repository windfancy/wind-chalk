/* 通道独立页（#/channel/:sessionId）：筛选、搜索、导出。 */

import { api } from "../api.js";
import { formatDateTime, formatTime } from "./ui.js";

const CHANNELS = [
  { value: "", label: "全部通道" },
  { value: "plan", label: "plan 计划" },
  { value: "execution", label: "execution 执行" },
  { value: "eval", label: "eval 评估" },
  { value: "context", label: "context 压缩" },
  { value: "system", label: "system 系统" },
];

export function mountChannelPage(root, options) {
  const view = { messages: [], sessionId: options.sessionId || null, hint: "", searching: false };

  root.textContent = "";
  const container = document.createElement("div");
  container.className = "settings";
  root.append(container);

  const card = document.createElement("section");
  card.className = "card";
  const title = document.createElement("h3");
  title.textContent = view.sessionId ? `数据通道 · ${view.sessionId}` : "数据通道";
  const hintLine = document.createElement("p");
  hintLine.className = "hint";
  hintLine.textContent =
    "服务端已落库的通道消息（与 SSE 同一份数据）。可按通道/kind 过滤，或全文搜索（LIKE，最近 2 万条里匹配）。";

  const filterRow = document.createElement("div");
  filterRow.className = "form-actions";
  const channelSelect = document.createElement("select");
  for (const item of CHANNELS) {
    const option = document.createElement("option");
    option.value = item.value;
    option.textContent = item.label;
    channelSelect.append(option);
  }
  const kindInput = document.createElement("input");
  kindInput.placeholder = "kind（如 approval.requested）";
  const reloadButton = document.createElement("button");
  reloadButton.textContent = "加载";
  const searchRow = document.createElement("div");
  searchRow.className = "form-actions";
  const searchInput = document.createElement("input");
  searchInput.placeholder = "全文搜索（payload 文本 / kind / actor）";
  const searchButton = document.createElement("button");
  searchButton.textContent = "搜索";
  const exportButton = document.createElement("button");
  exportButton.textContent = "导出当前列表 (JSON)";
  searchRow.append(searchInput, searchButton, exportButton);

  const hint = document.createElement("div");
  hint.className = "hint";
  const listBox = document.createElement("div");
  card.append(title, hintLine, filterRow, searchRow, hint, listBox);
  filterRow.append(channelSelect, kindInput, reloadButton);
  container.append(card);

  function setHint(text) {
    view.hint = text || "";
    hint.textContent = view.hint;
  }

  function render() {
    listBox.textContent = "";
    if (view.messages.length === 0) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = view.searching ? "没有匹配的消息" : "还没有通道消息";
      listBox.append(empty);
      return;
    }
    for (const message of view.messages) {
      const row = document.createElement("div");
      row.className = "tool-card";
      const head = document.createElement("div");
      head.className = "tool-head";
      const seq = document.createElement("span");
      seq.className = "tag";
      seq.textContent = `#${message.seq}`;
      const kind = document.createElement("strong");
      kind.textContent = `${message.channel}.${message.kind}`;
      const actor = document.createElement("span");
      actor.className = "badge";
      actor.textContent = message.actor;
      const time = document.createElement("span");
      time.className = "time";
      time.textContent = formatTime(message.ts ?? message.created_at);
      time.title = formatDateTime(message.ts ?? message.created_at);
      head.append(seq, time, kind, actor);
      if (message.run_id) {
        const run = document.createElement("span");
        run.className = "tag";
        run.textContent = message.run_id;
        head.append(run);
      }
      const payload = document.createElement("pre");
      payload.textContent = JSON.stringify(message.payload ?? {}, null, 2);
      row.append(head, payload);
      listBox.append(row);
    }
  }

  async function load() {
    if (!view.sessionId) {
      setHint("请选择一个会话（从工作台的消息里跳转过来）");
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
      setHint(`共 ${view.messages.length} 条`);
      render();
    } catch (error) {
      setHint(error.message);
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
      setHint(error.message);
    }
  }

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

  load();
  return () => {};
}
