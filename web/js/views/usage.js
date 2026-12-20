/* 用量面板（§4.6 / §4.7.4）：按角色汇总 tokens、成本与本地/云端占比。 */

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
  const summaryLine = document.createElement("div");
  summaryLine.className = "hint";
  const shareLine = document.createElement("div");
  shareLine.className = "notice";
  const table = document.createElement("div");
  card.append(title, summaryLine, shareLine, table);

  const refreshButton = document.createElement("button");
  refreshButton.textContent = "刷新";
  refreshButton.addEventListener("click", () => load());
  const actions = document.createElement("div");
  actions.className = "form-actions";
  actions.append(refreshButton);
  card.append(actions);

  container.append(card);
  root.append(container);

  function renderRow(row, isHeader = false) {
    const line = document.createElement("div");
    line.className = "profile-row";
    const cells = isHeader
      ? ["角色", "位置", "调用", "输入", "输出", "缓存读", "成本(USD)"]
      : [
          row.role,
          row.is_local ? "本地" : "云端",
          formatNumber(row.calls),
          formatNumber(row.input_tokens),
          formatNumber(row.output_tokens),
          formatNumber(row.cache_read_tokens),
          Number(row.cost_usd ?? 0).toFixed(4),
        ];
    for (const [index, text] of cells.entries()) {
      const span = document.createElement("span");
      span.className = index === 0 ? "name" : "tag";
      span.textContent = text;
      line.append(span);
    }
    return line;
  }

  async function load() {
    try {
      const payload = await api.usage();
      const totals = payload.totals ?? {};
      summaryLine.textContent = `共 ${formatNumber(totals.calls)} 次调用 · 输入 ${formatNumber(totals.input_tokens)} · 输出 ${formatNumber(totals.output_tokens)} · 缓存命中 ${formatNumber(totals.cache_read_tokens)} · 成本 ${Number(totals.cost_usd ?? 0).toFixed(4)} USD`;
      shareLine.textContent = `本地承担 ${payload.local_percent ?? 0}% · 云端承担 ${payload.cloud_percent ?? 0}%（按 token 计）`;
      shareLine.className = `notice ${(payload.local_percent ?? 0) >= 50 ? "ok" : ""}`;

      table.textContent = "";
      table.append(renderRow({}, true));
      const rows = payload.rows ?? [];
      if (rows.length === 0) {
        const empty = document.createElement("div");
        empty.className = "empty";
        empty.textContent = "还没有用量记录：跑一次会话就会出现在这里。";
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

  load();
  return () => {};
}
