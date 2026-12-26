/* 用量面板（§4.6 / §4.7.4）：两个维度（总计 / 当前会话），按角色汇总 tokens、缓存、成本与本地/云端占比。 */

import { api } from "../api.js";

function formatNumber(value) {
  return Number(value ?? 0).toLocaleString("zh-CN");
}

export function mountUsage(root) {
  root.textContent = "";
  const container = document.createElement("div");
  container.className = "settings";

  const card = document.createElement("section");
  card.className = "card";
  const title = document.createElement("h3");
  title.textContent = "用量台账";
  const hint = document.createElement("p");
  hint.className = "hint";
  hint.textContent = "区分两个维度：总计（全部会话）与当前会话（单个会话，含其子代理调用）。成本按模型计价字段或内置目录价估算。";

  // 维度切换：总计 / 当前会话（下拉选择会话，不手写 id）
  const controls = document.createElement("div");
  controls.className = "form-actions";
  const dimensionSelect = document.createElement("select");
  for (const [value, label] of [
    ["total", "总计（全部会话）"],
    ["session", "当前会话（选择会话）"],
  ]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = label;
    dimensionSelect.append(option);
  }
  const sessionSelect = document.createElement("select");
  sessionSelect.hidden = true;
  sessionSelect.title = "选择要查看用量的会话";
  const refreshButton = document.createElement("button");
  refreshButton.textContent = "刷新";
  refreshButton.type = "button";
  controls.append(dimensionSelect, sessionSelect, refreshButton);
  card.append(title, hint, controls);

  const summaryLine = document.createElement("div");
  summaryLine.className = "hint";
  const shareLine = document.createElement("div");
  shareLine.className = "notice";
  const table = document.createElement("div");
  card.append(summaryLine, shareLine, table);

  container.append(card);
  root.append(container);

  let sessions = [];

  function renderRow(row, isHeader = false) {
    const line = document.createElement("div");
    line.className = "profile-row";
    const cost = Number(row.cost_usd ?? 0);
    const cells = isHeader
      ? ["角色", "位置", "调用", "输入(未命中)", "缓存读", "缓存写", "输出", "成本(USD)"]
      : [
          row.role,
          row.is_local ? "本地" : "云端",
          formatNumber(row.calls),
          formatNumber(row.input_tokens),
          formatNumber(row.cache_read_tokens),
          formatNumber(row.cache_creation_tokens),
          formatNumber(row.output_tokens),
          cost > 0 ? cost.toFixed(4) : "0.0000（未定价或免费）",
        ];
    for (const [index, text] of cells.entries()) {
      const span = document.createElement("span");
      span.className = index === 0 ? "name" : "tag";
      span.textContent = text;
      line.append(span);
    }
    return line;
  }

  async function loadSessions() {
    try {
      const payload = await api.listSessions("all", 200);
      sessions = payload.sessions ?? [];
    } catch {
      sessions = [];
    }
    sessionSelect.textContent = "";
    const placeholder = document.createElement("option");
    placeholder.value = "";
    placeholder.textContent = sessions.length ? "请选择会话…" : "（还没有会话）";
    sessionSelect.append(placeholder);
    for (const session of sessions) {
      const option = document.createElement("option");
      option.value = session.id;
      option.textContent = `${session.title || session.id}${session.archived_at ? "（已归档）" : ""}`;
      sessionSelect.append(option);
    }
  }

  async function load() {
    const dimension = dimensionSelect.value;
    sessionSelect.hidden = dimension !== "session";
    if (dimension === "session" && !sessionSelect.value) {
      summaryLine.textContent = "请选择要查看用量的会话";
      table.textContent = "";
      return;
    }
    try {
      const params = dimension === "session" ? { session_id: sessionSelect.value } : {};
      const payload = await api.usage(params);
      const totals = payload.totals ?? {};
      const scopeLabel =
        dimension === "session"
          ? `当前会话 ${sessions.find((item) => item.id === sessionSelect.value)?.title || sessionSelect.value}`
          : "总计（全部会话）";
      summaryLine.textContent = `${scopeLabel} · 共 ${formatNumber(totals.calls)} 次调用 · 输入(未命中) ${formatNumber(totals.input_tokens)} · 缓存读 ${formatNumber(totals.cache_read_tokens)} · 缓存写 ${formatNumber(totals.cache_creation_tokens ?? 0)} · 输出 ${formatNumber(totals.output_tokens)} · 成本 ${Number(totals.cost_usd ?? 0).toFixed(4)} USD`;
      shareLine.textContent = `本地承担 ${payload.local_percent ?? 0}% · 云端承担 ${payload.cloud_percent ?? 0}%（按 token 计）`;
      shareLine.className = `notice ${(payload.local_percent ?? 0) >= 50 ? "ok" : ""}`;

      table.textContent = "";
      table.append(renderRow({}, true));
      const rows = payload.rows ?? [];
      if (rows.length === 0) {
        const empty = document.createElement("div");
        empty.className = "empty";
        empty.textContent = "该维度还没有用量记录：跑一次会话就会出现在这里。";
        table.append(empty);
        return;
      }
      for (const row of rows) {
        table.append(renderRow(row));
      }
    } catch (error) {
      summaryLine.textContent = `读取用量失败：${error.message}`;
    }
  }

  dimensionSelect.addEventListener("change", () => {
    if (dimensionSelect.value === "session" && sessionSelect.options.length > 0) {
      sessionSelect.hidden = false;
    } else if (dimensionSelect.value === "session") {
      sessionSelect.hidden = false;
    } else {
      sessionSelect.hidden = true;
    }
    load();
  });
  sessionSelect.addEventListener("change", () => load());
  refreshButton.addEventListener("click", async () => {
    await loadSessions();
    await load();
  });

  (async () => {
    await loadSessions();
    await load();
  })();
  return () => {};
}
