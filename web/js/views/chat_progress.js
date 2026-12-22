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
        superseded: "已废弃",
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
      const gaps = Array.isArray(payload.gaps) && payload.gaps.length > 0
        ? `（gaps：${clip(payload.gaps.join("；"), 160)}）`
        : "";
      const loops = payload.loops > 0 ? `（重规划 ${payload.loops} 轮）` : "";
      return {
        level: met ? "ok" : "bad",
        text: `目标结果：${met ? "达成" : "未达成"}${failed}${gaps}${loops}`,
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
