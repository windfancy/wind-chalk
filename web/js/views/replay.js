/* 运行回放（#/replay/:runId）：按通道日志回放一条运行的事件时间线（只读）。 */

import { api } from "../api.js";
import { formatDateTime, formatTime } from "./ui.js";

export function mountReplay(root, options) {
  root.textContent = "";
  const container = document.createElement("div");
  container.className = "settings";
  root.append(container);

  const card = document.createElement("section");
  card.className = "card";
  const title = document.createElement("h3");
  title.textContent = `运行回放 · ${options.runId}`;
  const hint = document.createElement("div");
  hint.className = "hint";
  const summary = document.createElement("div");
  const timeline = document.createElement("div");
  card.append(title, hint, summary, timeline);
  container.append(card);

  async function load() {
    try {
      const payload = await api.runReplay(options.runId);
      const run = payload.run ?? {};
      const head = document.createElement("div");
      head.className = "form-actions";
      for (const text of [
        `状态：${run.status ?? "?"}`,
        `开始：${formatDateTime(run.started_at) || "?"}`,
        `结束：${formatDateTime(run.ended_at) || "-"}`,
        `tokens：${run.spent_tokens ?? 0}`,
        `轮次：${run.spent_turns ?? 0}`,
      ]) {
        const chip = document.createElement("span");
        chip.className = "badge";
        chip.textContent = text;
        head.append(chip);
      }
      summary.textContent = "";
      summary.append(head);
      if (run.error) {
        const error = document.createElement("div");
        error.className = "hint";
        error.textContent = `错误：${run.error}`;
        summary.append(error);
      }

      timeline.textContent = "";
      const channel = payload.channel ?? [];
      hint.textContent = `通道事件 ${channel.length} 条 · 工具调用 ${(payload.tool_calls ?? []).length} 次 · 证据 ${(payload.evidence_ids ?? []).length} 条`;
      if (channel.length === 0) {
        const empty = document.createElement("div");
        empty.className = "empty";
        empty.textContent = "这条运行没有通道事件";
        timeline.append(empty);
        return;
      }
      for (const message of channel) {
        const row = document.createElement("div");
        row.className = "tool-card";
        const rowHead = document.createElement("div");
        rowHead.className = "tool-head";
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
        rowHead.append(seq, time, kind, actor);
        const payloadNode = document.createElement("pre");
        payloadNode.textContent = JSON.stringify(message.payload ?? {}, null, 2);
        row.append(rowHead, payloadNode);
        timeline.append(row);
      }
    } catch (error) {
      hint.textContent = error.message;
    }
  }

  load();
  return () => {};
}
