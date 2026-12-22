/* 运行回放（#/replay/:runId）：按通道日志回放一条运行的事件时间线（只读）。
 * 不带 runId 时（#/replay）显示运行选择器：会话下拉 → 该会话最近运行列表 → 打开回放。 */

import { api } from "../api.js";
import { button, el, select } from "../dom.js";
import { describeError, formatDateTime, formatTime, preparePage } from "./ui.js";

function renderReplay(container, runId) {
  const card = el("section", "card");
  const title = el("h3", null, `运行回放 · ${runId}`);
  const hint = el("div", "hint");
  const summary = el("div");
  const timeline = el("div");
  card.append(title, hint, summary, timeline);
  container.append(card);

  async function load() {
    try {
      const payload = await api.runReplay(runId);
      const run = payload.run ?? {};
      const head = el("div", "form-actions");
      for (const text of [
        `状态：${run.status ?? "?"}`,
        `开始：${formatDateTime(run.started_at) || "?"}`,
        `结束：${formatDateTime(run.ended_at) || "-"}`,
        `tokens：${run.spent_tokens ?? 0}`,
        `轮次：${run.spent_turns ?? 0}`,
      ]) {
        head.append(el("span", "badge", text));
      }
      summary.textContent = "";
      summary.append(head);
      if (run.error) {
        summary.append(el("div", "hint", `错误：${run.error}`));
      }

      timeline.textContent = "";
      const channel = payload.channel ?? [];
      hint.textContent = `通道事件 ${channel.length} 条 · 工具调用 ${(payload.tool_calls ?? []).length} 次 · 证据 ${(payload.evidence_ids ?? []).length} 条`;
      if (channel.length === 0) {
        timeline.append(el("div", "empty", "这条运行没有通道事件"));
        return;
      }
      for (const message of channel) {
        const row = el("div", "tool-card");
        const rowHead = el("div", "tool-head");
        const seq = el("span", "tag", `#${message.seq}`);
        const at = message.ts ?? message.created_at;
        const time = el("span", "time", formatTime(at));
        time.title = formatDateTime(at);
        const kind = el("strong", null, `${message.channel}.${message.kind}`);
        const actor = el("span", "badge", message.actor);
        rowHead.append(seq, time, kind, actor);
        const payloadNode = el("pre", null, JSON.stringify(message.payload ?? {}, null, 2));
        row.append(rowHead, payloadNode);
        timeline.append(row);
      }
    } catch (error) {
      hint.textContent = describeError(error);
    }
  }

  load();
}

/// 没有 runId 时：选会话 → 从该会话通道里挑一条运行（不用手敲 run id）。
function renderRunPicker(container) {
  const card = el("section", "card");
  card.append(el("h3", null, "选择要回放的运行"));
  card.append(
    el(
      "p",
      "hint",
      "先从下拉里选会话，再从该会话的最近运行里选一条（数据来自通道消息里的 run_id，新的在前）。",
    ),
  );
  const row = el("div", "form-actions");
  const sessionSelect = select([{ value: "", label: "加载会话中…" }]);
  const runSelect = select([{ value: "", label: "（先选择会话）" }]);
  const openButton = button("打开回放", { className: "primary" });
  openButton.disabled = true;
  row.append(sessionSelect, runSelect, openButton);
  const notice = el("div");
  card.append(row, notice);
  container.append(card);

  let sessions = [];

  function fillRuns(runIds) {
    runSelect.textContent = "";
    if (runIds.length === 0) {
      const option = document.createElement("option");
      option.value = "";
      option.textContent = "（该会话还没有带 run_id 的通道消息）";
      runSelect.append(option);
      openButton.disabled = true;
      return;
    }
    for (const runId of runIds) {
      const option = document.createElement("option");
      option.value = runId;
      option.textContent = runId;
      runSelect.append(option);
    }
    openButton.disabled = false;
  }

  async function loadRuns() {
    const sessionId = sessionSelect.value;
    if (!sessionId) {
      return;
    }
    try {
      const payload = await api.channel(sessionId, { limit: 300 });
      const runIds = [];
      for (const message of payload.messages ?? []) {
        if (message.run_id && !runIds.includes(message.run_id)) {
          runIds.unshift(message.run_id);
        }
      }
      fillRuns(runIds);
      notice.textContent = "";
    } catch (error) {
      fillRuns([]);
      notice.textContent = describeError(error);
    }
  }

  sessionSelect.addEventListener("change", loadRuns);
  runSelect.addEventListener("change", () => {
    openButton.disabled = !runSelect.value;
  });
  openButton.addEventListener("click", () => {
    if (runSelect.value) {
      window.location.hash = `#/replay/${encodeURIComponent(runSelect.value)}`;
    }
  });

  api
    .listSessions()
    .then((payload) => {
      sessions = payload.sessions ?? [];
      sessionSelect.textContent = "";
      if (sessions.length === 0) {
        const option = document.createElement("option");
        option.value = "";
        option.textContent = "（还没有会话）";
        sessionSelect.append(option);
        return;
      }
      for (const session of sessions) {
        const option = document.createElement("option");
        option.value = session.id;
        option.textContent = `${session.title || session.id}（${session.id}）`;
        sessionSelect.append(option);
      }
      return loadRuns();
    })
    .catch((error) => {
      notice.textContent = describeError(error);
    });
}

export function mountReplay(root, options) {
  const container = preparePage(
    root,
    "运行回放",
    "按通道日志回放一条运行的事件时间线（只读）；也可从数据通道页点击 run_id 直接进入。",
  );
  if (options.runId) {
    renderReplay(container, options.runId);
  } else {
    renderRunPicker(container);
  }
  return () => {};
}
