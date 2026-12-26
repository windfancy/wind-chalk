/* 工作台进度/反馈解析与渲染（从 chat.js 拆出）：通道 topic → 人类可读进度行。
 * 纯函数 + view 显式传参，`view.progress` / `view.runFeedback` 由调用方持有。 */

import { formatTime } from "./ui.js";

export function channelTopic(message) {
  const channel = message.channel ?? "";
  const kind = message.kind ?? "";
  if (!channel || !kind || kind.startsWith(`${channel}.`)) {
    return kind;
  }
  return `${channel}.${kind}`;
}

export function pushProgress(view, ts, level, text) {
  if (!text) return;
  view.progress.push({ ts: ts ?? Date.now(), level: level || "info", text });
  if (view.progress.length > 60) {
    view.progress.splice(0, view.progress.length - 60);
  }
}

export function describeProgress(topic, payload) {
  const clip = (text, max = 220) => {
    const clean = String(text ?? "").replace(/\s+/g, " ").trim();
    return clean.length > max ? `${clean.slice(0, max)}…` : clean;
  };
  switch (topic) {
    case "execution.summary": {
      const nodes = payload.nodes ?? [];
      const failed = (payload.failed ?? 0) + (payload.skipped ?? 0);
      return {
        level: failed > 0 ? "bad" : "ok",
        text: `计划汇总：共 ${payload.total ?? nodes.length} 个节点 · 完成 ${payload.done ?? 0} · 失败 ${payload.failed ?? 0} · 跳过 ${payload.skipped ?? 0}`,
      };
    }
    case "plan.task.status": {
      const status = payload.status ?? "unknown";
      const labels = {
        pending: "待执行",
        dispatched: "已下发",
        in_progress: "执行中",
        running: "执行中",
        done: "执行完成",
        failed: "失败",
        skipped: "已跳过",
      };
      const reason = payload.reason ? `（${clip(payload.reason, 80)}）` : "";
      return {
        level: status === "failed" ? "bad" : status === "done" ? "ok" : "info",
        text: `节点 ${payload.task_id ?? "?"} → ${labels[status] ?? status}${reason}`,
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
    case "system.report": {
      return { level: "ok", text: `完成报告已生成：${clip(payload.conclusion, 160)}` };
    }
    case "system.done": {
      const outcome = payload.outcome ?? payload.status ?? "completed";
      if (outcome === "completed" && !payload.error) {
        return { level: "ok", text: "运行完成（见上方完成报告）" };
      }
      return {
        level: "bad",
        text: `运行未成功（${outcome}，见上方完成报告）${payload.error ? `：${clip(payload.error, 300)}` : ""}`,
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

export function hydrateProgress(view, messages) {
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
      pushProgress(view, message.ts, info.level, info.text);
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

export function progressPanel(view) {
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
