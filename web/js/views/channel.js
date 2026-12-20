/* 数据通道面板（§8）：按 channel 过滤、实时追加、按 seq 幂等、展开看 payload。 */

import { formatDateTime, formatTime } from "./ui.js";
const CHANNELS = ["all", "plan", "execution", "eval", "context", "system"];

export function createChannelPanel() {
  const state = { messages: [], filter: "all", seen: new Set(), taskFilter: null };

  const element = document.createElement("div");
  element.className = "drawer collapsed";

  const head = document.createElement("div");
  head.className = "drawer-head";
  const toggle = document.createElement("button");
  toggle.textContent = "数据通道";
  toggle.addEventListener("click", () => {
    element.classList.toggle("collapsed");
    toggle.textContent = element.classList.contains("collapsed") ? "数据通道" : "收起数据通道";
  });
  head.append(toggle);

  const filters = document.createElement("div");
  filters.className = "filters";
  const filterButtons = new Map();
  for (const channel of CHANNELS) {
    const button = document.createElement("button");
    button.textContent = channel === "all" ? "全部" : channel;
    if (channel === "all") {
      button.classList.add("active");
    }
    button.addEventListener("click", () => {
      state.filter = channel;
      for (const [name, node] of filterButtons) {
        node.classList.toggle("active", name === channel);
      }
      render();
    });
    filterButtons.set(channel, button);
    filters.append(button);
  }
  const count = document.createElement("span");
  count.className = "tag";
  head.append(filters, count);

  const list = document.createElement("div");
  list.className = "channel-list";

  element.append(head, list);

  function summaryOf(payload) {
    if (!payload || typeof payload !== "object") {
      return "";
    }
    for (const key of ["summary", "text", "message", "outcome", "error", "reason", "tool_name", "kind", "to", "name", "status", "title", "result_summary", "subagent_id"]) {
      const value = payload[key];
      if (typeof value === "string" && value.length > 0) {
        return value.length > 120 ? `${value.slice(0, 120)}…` : value;
      }
    }
    const compact = JSON.stringify(payload);
    return compact.length > 120 ? `${compact.slice(0, 120)}…` : compact;
  }

  function rowFor(message) {
    const row = document.createElement("div");
    row.className = "channel-row";
    const time = document.createElement("span");
    time.className = "time";
    time.textContent = formatTime(message.ts ?? message.created_at);
    time.title = formatDateTime(message.ts ?? message.created_at);
    const seq = document.createElement("span");
    seq.className = "seq";
    seq.textContent = `#${message.seq}`;
    const channel = document.createElement("span");
    channel.textContent = message.channel;
    const kind = document.createElement("span");
    kind.textContent = message.kind;
    const details = document.createElement("details");
    const summary = document.createElement("summary");
    summary.textContent = `${message.actor}: ${summaryOf(message.payload)}`;
    const pre = document.createElement("pre");
    pre.textContent = JSON.stringify(message.payload, null, 2);
    details.append(summary, pre);
    row.append(time, seq, channel, kind, details);

    // 跳转：证据类消息（M3）直接链到证据原文；带 task_id 的可按任务筛选。
    const evidenceId = message.payload?.evidence_id ?? message.payload?.evidence_refs?.[0];
    if (evidenceId) {
      const link = document.createElement("a");
      link.href = `/api/evidence/${encodeURIComponent(evidenceId)}/raw`;
      link.target = "_blank";
      link.rel = "noopener";
      link.textContent = "证据";
      link.title = `查看 ${evidenceId} 原文`;
      row.append(link);
    }
    if (message.task_id) {
      const filter = document.createElement("button");
      filter.textContent = message.task_id;
      filter.title = "只看这个任务的消息";
      filter.addEventListener("click", () => {
        state.filter = "all";
        render();
        setTaskFilter(message.task_id);
      });
      row.append(filter);
    }
    return row;
  }

  /** 按 task_id 过滤（点击通道行里的任务键触发）。 */
  function setTaskFilter(taskId) {
    state.taskFilter = state.taskFilter === taskId ? null : taskId;
    render();
  }

  function render() {
    list.textContent = "";
    const visible = state.messages.filter(
      (message) =>
        (state.filter === "all" || message.channel === state.filter) &&
        (!state.taskFilter || message.task_id === state.taskFilter),
    );
    count.textContent = `${visible.length}/${state.messages.length}${state.taskFilter ? ` · 只看 ${state.taskFilter}` : ""}`;
    if (visible.length === 0) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = "还没有通道消息";
      list.append(empty);
      return;
    }
    const fragment = document.createDocumentFragment();
    for (const message of visible) {
      fragment.append(rowFor(message));
    }
    list.append(fragment);
    list.scrollTop = list.scrollHeight;
  }

  /** 追加一条（按 seq 去重；重复投递不重复渲染）。 */
  function append(message) {
    if (!message || typeof message.seq !== "number") {
      return;
    }
    if (state.seen.has(message.seq)) {
      return;
    }
    state.seen.add(message.seq);
    state.messages.push(message);
    // 上限保护：只保留最近 500 条
    if (state.messages.length > 500) {
      const dropped = state.messages.splice(0, state.messages.length - 500);
      for (const message of dropped) {
        state.seen.delete(message.seq);
      }
    }
    const visible = state.filter === "all" || message.channel === state.filter;
    if (visible) {
      list.append(rowFor(message));
      if (state.messages.length <= 500) {
        list.scrollTop = list.scrollHeight;
      }
      count.textContent = `${state.messages.filter((m) => state.filter === "all" || m.channel === state.filter).length}/${state.messages.length}`;
    } else {
      count.textContent = `${state.messages.filter((m) => state.filter === "all" || m.channel === state.filter).length}/${state.messages.length}`;
    }
    if (list.querySelector(".empty")) {
      list.querySelector(".empty").remove();
    }
  }

  /** 全量替换（初次加载或重连补放）。 */
  function setAll(messages) {
    state.messages = [];
    state.seen = new Set();
    for (const message of messages ?? []) {
      if (typeof message?.seq === "number" && !state.seen.has(message.seq)) {
        state.seen.add(message.seq);
        state.messages.push(message);
      }
    }
    state.messages.sort((a, b) => a.seq - b.seq);
    render();
  }

  function clear() {
    state.messages = [];
    state.seen = new Set();
    render();
  }

  function lastSeq() {
    return state.messages.length === 0 ? 0 : state.messages[state.messages.length - 1].seq;
  }

  render();

  return { element, append, setAll, clear, lastSeq, expand: () => element.classList.remove("collapsed") };
}
