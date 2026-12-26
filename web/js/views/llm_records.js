/* 模型记录页：查看每次模型请求/响应（审计/排查），支持按会话、运行、角色过滤与清空。 */

import { api } from "../api.js";
import { describeError, el, formatDateTime, preparePage, showNotice } from "./ui.js";

const ROLES = [
  ["", "全部角色"],
  ["executor", "executor"],
  ["planner", "planner"],
  ["memory", "memory"],
  ["compactor", "compactor"],
  ["digest", "digest"],
  ["worker", "worker"],
  ["approver", "approver"],
];

export function mountLlmRecords(root) {
  const container = preparePage(
    root,
    "模型记录",
    "记录每次模型请求与响应（已做密钥脱敏与长度截断）。可在「设置 → 模型记录」里开关或调整保留条数。",
  );

  const filterCard = el("section", "card");
  const filterForm = el("form", "form-grid");
  const fieldOf = (caption, input, wide = false) => {
    const label = el("label", `field${wide ? " wide" : ""}`);
    label.append(el("span", null, caption), input);
    return label;
  };
  const sessionInput = document.createElement("input");
  sessionInput.type = "text";
  sessionInput.placeholder = "会话 id（可留空）";
  const runInput = document.createElement("input");
  runInput.type = "text";
  runInput.placeholder = "运行 id（可留空）";
  const roleSelect = document.createElement("select");
  for (const [value, label] of ROLES) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = label;
    roleSelect.append(option);
  }
  const limitInput = document.createElement("input");
  limitInput.type = "number";
  limitInput.min = "1";
  limitInput.max = "500";
  limitInput.value = "100";
  // 视图切换：列表 / 时间线（按日期分组的请求时间轴）
  const viewSelect = document.createElement("select");
  for (const [value, label] of [
    ["list", "列表"],
    ["timeline", "时间线"],
  ]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = label;
    viewSelect.append(option);
  }
  const actions = el("div", "form-actions");
  const refreshButton = el("button", "primary", "查询");
  refreshButton.type = "submit";
  const clearButton = el("button", null, "清空记录（按会话/全部）");
  clearButton.type = "button";
  actions.append(refreshButton, clearButton);
  filterForm.append(
    fieldOf("会话 id", sessionInput),
    fieldOf("运行 id", runInput),
    fieldOf("角色", roleSelect),
    fieldOf("条数上限", limitInput),
    fieldOf("视图", viewSelect),
    actions,
  );
  const notice = el("div");
  filterCard.append(el("h3", null, "筛选"), filterForm, notice);

  const listCard = el("section", "card");
  listCard.append(el("h3", null, "请求列表"));
  const listBox = el("div");
  listCard.append(listBox);

  const detailCard = el("section", "card");
  detailCard.hidden = true;
  detailCard.append(el("h3", null, "请求详情"));
  const detailMeta = el("div", "hint");
  const detailBody = el("pre", "code-block");
  detailBody.style.whiteSpace = "pre-wrap";
  detailBody.style.maxHeight = "560px";
  detailBody.style.overflow = "auto";
  detailCard.append(detailMeta, detailBody);

  container.append(filterCard, listCard, detailCard);

  function queryParams() {
    return {
      session_id: sessionInput.value.trim(),
      run_id: runInput.value.trim(),
      role: roleSelect.value,
      limit: limitInput.value || 100,
    };
  }

  async function showDetail(id) {
    try {
      const record = await api.llmRecord(id);
      detailCard.hidden = false;
      const tokens = `${record.input_tokens}/${record.output_tokens}`;
      detailMeta.textContent = `#${record.id} · ${formatDateTime(record.created_at)} · 角色 ${record.role} · ${record.profile ?? "-"} / ${record.model ?? "-"} · tokens ${tokens} · ${record.duration_ms} ms · ${record.status}${record.error ? `（${record.error}）` : ""}`;
      const lines = [];
      lines.push("=== 请求（request）===");
      lines.push(JSON.stringify(record.request, null, 2));
      lines.push("");
      lines.push("=== 响应文本（response_text）===");
      lines.push(record.response_text ?? "");
      if (Array.isArray(record.tool_calls) && record.tool_calls.length > 0) {
        lines.push("");
        lines.push("=== 工具调用（tool_calls）===");
        lines.push(JSON.stringify(record.tool_calls, null, 2));
      }
      detailBody.textContent = lines.join("\n");
      detailCard.scrollIntoView({ behavior: "smooth", block: "start" });
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  }

  function renderRows(records) {
    listBox.textContent = "";
    if (records.length === 0) {
      listBox.append(el("div", "empty", "还没有模型记录：跑一次会话或让模型调用一次就会出现。"));
      return;
    }
    if (viewSelect.value === "timeline") {
      renderTimeline(records);
      return;
    }
    for (const record of records) {
      const row = el("div", "profile-row");
      row.style.cursor = "pointer";
      row.title = record.response_preview || "";
      row.append(
        el("span", "name", `#${record.id} ${formatDateTime(record.created_at)}`),
        el("span", "tag", record.role),
        el("span", "tag", record.model || record.profile || "-"),
        el("span", "tag", `${record.input_tokens}/${record.output_tokens} tok`),
        el("span", "tag", `${record.duration_ms} ms`),
        el("span", "tag", record.status === "ok" ? "成功" : "失败"),
      );
      row.addEventListener("click", () => showDetail(record.id));
      listBox.append(row);
    }
  }

  /// 时间线视图：按本地日期分组，左侧时间轴节点 + 请求卡片。
  function renderTimeline(records) {
    const sorted = [...records].sort((a, b) =>
      String(b.created_at ?? "").localeCompare(String(a.created_at ?? "")),
    );
    const timeline = el("div", "timeline");
    let lastDay = null;
    for (const record of sorted) {
      const date = new Date(record.created_at ?? "");
      const day = Number.isNaN(date.getTime())
        ? "未知日期"
        : date.toLocaleDateString("zh-CN", { year: "numeric", month: "2-digit", day: "2-digit" });
      if (day !== lastDay) {
        timeline.append(el("div", "timeline-day", day));
        lastDay = day;
      }
      const time = Number.isNaN(date.getTime())
        ? ""
        : date.toLocaleTimeString("zh-CN", { hour12: false });
      const item = el("div", `timeline-item${record.status === "ok" ? "" : " fail"}`);
      item.title = record.response_preview || "";
      item.append(
        el("span", "timeline-time", time),
        el("span", "badge", record.role),
        el("span", "tag", record.model || record.profile || "-"),
        el("span", "tag", `${formatNumber(record.input_tokens)}→${formatNumber(record.output_tokens)} tok`),
        el("span", "tag", `${record.duration_ms} ms`),
        el("span", "tag", record.status === "ok" ? "成功" : "失败"),
        el("span", "hint", `#${record.id}`),
      );
      item.addEventListener("click", () => showDetail(record.id));
      timeline.append(item);
    }
    listBox.append(timeline);
  }

  function formatNumber(value) {
    return Number(value ?? 0).toLocaleString("zh-CN");
  }

  let lastRecords = [];

  async function load() {
    showNotice(notice, "", "");
    try {
      const payload = await api.llmRecords(queryParams());
      lastRecords = payload.records ?? [];
      renderRows(lastRecords);
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  }

  filterForm.addEventListener("submit", (event) => {
    event.preventDefault();
    load();
  });
  viewSelect.addEventListener("change", () => {
    if (lastRecords.length > 0) {
      renderRows(lastRecords);
    }
  });
  clearButton.addEventListener("click", async () => {
    const sessionId = sessionInput.value.trim();
    const scope = sessionId ? `会话 ${sessionId}` : "全部";
    if (!window.confirm(`确认清空${scope}的模型记录？此操作不可恢复。`)) {
      return;
    }
    try {
      const payload = await api.clearLlmRecords(sessionId || undefined);
      showNotice(notice, "ok", `已清空 ${payload.deleted ?? 0} 条记录。`);
      detailCard.hidden = true;
      load();
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  });

  load();
  return () => {};
}
