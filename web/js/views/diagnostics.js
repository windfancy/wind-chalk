/* 诊断页（#/diagnostics）：health / 工具与 CLI-tool / MCP 配置 / 信任目录 / 日志尾部。 */

import { api } from "../api.js";

export function mountDiagnostics(root) {
  root.textContent = "";
  const container = document.createElement("div");
  container.className = "settings";
  root.append(container);

  const header = document.createElement("section");
  header.className = "card";
  const title = document.createElement("h3");
  title.textContent = "诊断";
  const hint = document.createElement("p");
  hint.className = "hint";
  hint.textContent =
    "与 `wind-chalk doctor` 互补的在线自检：健康状态、工具/CLI-tool、MCP 配置、信任目录、日志尾部（已脱敏）。";
  const refresh = document.createElement("button");
  refresh.className = "primary";
  refresh.textContent = "刷新";
  header.append(title, hint, refresh);
  container.append(header);

  const sections = [];
  function section(name) {
    const card = document.createElement("section");
    card.className = "card";
    const heading = document.createElement("h3");
    heading.textContent = name;
    const body = document.createElement("div");
    card.append(heading, body);
    container.append(card);
    sections.push({ body });
    return body;
  }

  const healthBody = section("健康状态（/api/health）");
  const toolsBody = section("工具（内置 + 生效的 CLI-tool）");
  const mcpBody = section("MCP 配置（只展示，不启动 server）");
  const logsBody = section("日志（实时滚动，已脱敏）");

  const logControls = document.createElement("div");
  logControls.className = "form-actions";
  const autoLabel = document.createElement("label");
  autoLabel.className = "switch";
  const autoCheck = document.createElement("input");
  autoCheck.type = "checkbox";
  autoCheck.checked = true;
  const autoTrack = document.createElement("span");
  autoTrack.className = "track";
  const autoText = document.createElement("span");
  autoText.textContent = "自动刷新（2s）";
  autoLabel.append(autoCheck, autoTrack, autoText);
  const logInfo = document.createElement("span");
  logInfo.className = "hint";
  const reloadLogs = document.createElement("button");
  reloadLogs.type = "button";
  reloadLogs.textContent = "刷新日志";
  logControls.append(autoLabel, reloadLogs, logInfo);
  logsBody.append(logControls);
  const logPre = document.createElement("pre");
  logPre.className = "log-live";
  logsBody.append(logPre);

  async function loadLogs() {
    try {
      const logs = await api.logs(300);
      const lines = logs.lines ?? [];
      logPre.textContent = lines.length > 0 ? lines.join("\n") : `（日志为空：${logs.path ?? ""}）`;
      logInfo.textContent = `共 ${logs.total_lines ?? lines.length} 行 · ${logs.path ?? ""}`;
      if (autoCheck.checked) {
        logPre.scrollTop = logPre.scrollHeight;
      }
    } catch (error) {
      logPre.textContent = describeText(error);
    }
  }

  function describeText(error) {
    return error?.message ?? String(error);
  }

  const logTimer = setInterval(() => {
    if (autoCheck.checked) {
      loadLogs();
    }
  }, 2000);
  reloadLogs.addEventListener("click", loadLogs);

  function node(value) {
    const element = document.createElement("pre");
    element.textContent = typeof value === "string" ? value : JSON.stringify(value, null, 2);
    return element;
  }

  function pre(body, value) {
    body.textContent = "";
    body.append(node(value));
  }

  function renderHealthIssues(health) {
    healthBody.textContent = "";
    const issues = Array.isArray(health.config_issues) ? health.config_issues : [];
    const box = document.createElement("div");
    box.className = "rule-list";
    if (issues.length === 0) {
      const ok = document.createElement("div");
      ok.className = "hint";
      ok.textContent = "配置体检通过：规则 JSON、目标范围、角色绑定与压缩阈值均无问题";
      box.append(ok);
    } else {
      for (const issue of issues) {
        const row = document.createElement("div");
        row.className = "rule-row";
        const badge = document.createElement("span");
        badge.className = `badge ${issue.level === "error" ? "failed" : "running"}`;
        badge.textContent = issue.level ?? "warning";
        const detail = document.createElement("div");
        detail.className = "rule-detail";
        detail.textContent = `${issue.key}: ${issue.message}`;
        row.append(badge, detail);
        box.append(row);
      }
    }
    healthBody.append(box, node(health));
  }

  async function load() {
    try {
      renderHealthIssues(await api.health());
    } catch (error) {
      healthBody.textContent = error.message;
    }
    try {
      const tools = await api.tools();
      const lines = [
        ...(tools.builtin ?? []).map((tool) => `[内置] ${tool.name}（${tool.risk ?? "?"}）：${tool.description ?? ""}`),
        ...(tools.cli_tools ?? []).map(
          (tool) =>
            `[CLI ${tool.source} · 启用=${tool.enabled ? "是" : "否"}${tool.active ? "" : " · 未生效"} · 审批=${tool.approval ?? "inherit"}] ${tool.name}（${tool.risk}）：${tool.command} ${tool.args.join(" ")}`,
        ),
      ];
      pre(toolsBody, lines.join("\n") || "（没有工具）");
    } catch (error) {
      toolsBody.textContent = error.message;
    }
    try {
      const mcp = await api.mcpServers();
      pre(mcpBody, mcp);
    } catch (error) {
      mcpBody.textContent = error.message;
    }
    try {
      await loadLogs();
    } catch (error) {
      logsBody.textContent = error.message;
    }
  }

  refresh.addEventListener("click", () => {
    load();
    loadLogs();
  });
  load();
  return () => clearInterval(logTimer);
}
