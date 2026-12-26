/* 工具页（artex 风格卡片网格）：
 * - 每个工具一张卡：启用/关闭开关 + 审批等级（继承/需要审批/直接放行）+ 风险档覆盖
 * - CLI-tool 注册：可选可执行文件路径、自动识别参数与策略
 * - MCP server：列表 + 探测工具
 */

import { api } from "../api.js";
import { describeError, el, pickServerPath, preparePage, showNotice } from "./ui.js";

const RISK_OPTIONS = [
  ["", "默认风险档"],
  ["low", "低"],
  ["medium", "中"],
  ["high", "高"],
  ["critical", "紧急"],
];
const APPROVAL_OPTIONS = [
  ["inherit", "审批：按规则"],
  ["require", "审批：必须批准"],
  ["allow", "审批：免审批"],
];

export function mountTools(root) {
  const container = preparePage(
    root,
    "工具",
    "内置工具 + CLI-tool（cli-tools.json）+ MCP server（mcp.json）。每张卡片可独立启用/关闭并设置审批等级与风险档覆盖；硬拒规则始终优先。",
  );

  // ---------------- 作用域（工作空间 = 项目目录） ----------------
  const cwdCard = el("section", "card");
  cwdCard.append(el("h3", null, "工作空间作用域（项目目录）"));
  cwdCard.append(
    el("p", "hint", "工作空间目录（即项目目录）下的 .wind-chalk 配置（cli-tools.json / mcp.json）需先在「审批与安全」信任。用「选择目录…」调用系统对话框选择，留空只看全局。"),
  );
  const cwdInput = document.createElement("input");
  cwdInput.type = "text";
  cwdInput.placeholder = "工作空间目录（绝对路径；留空只看全局）";
  const cwdPickButton = el("button", null, "选择目录…");
  cwdPickButton.type = "button";
  const cwdRow = el("div", "composer-actions");
  cwdRow.append(cwdInput, cwdPickButton);
  cwdCard.append(cwdRow);
  container.append(cwdCard);
  cwdPickButton.addEventListener("click", async () => {
    const picked = await pickServerPath({
      kind: "dir",
      title: "选择工作空间（项目）目录",
    });
    if (picked) {
      cwdInput.value = picked;
      loadTools();
      loadMcp(false);
    }
  });

  // ---------------- 工具卡片网格 ----------------
  const gridCard = el("section", "card");
  gridCard.append(el("h3", null, "工具卡片"));
  const gridActions = el("div", "form-actions");
  const refreshAll = el("button", null, "刷新");
  refreshAll.type = "button";
  gridActions.append(refreshAll);
  const gridNotice = el("div");
  const grid = el("div", "tool-grid");
  gridCard.append(gridActions, gridNotice, grid);
  container.append(gridCard);

  // ---------------- CLI-tool 注册 ----------------
  const cliCard = el("section", "card");
  cliCard.append(el("h3", null, "注册 CLI-tool"));
  cliCard.append(
    el("p", "hint", "选择或填写可执行文件路径；点「自动识别参数与策略」会跑 --help 自动生成工具名/描述/参数 schema/风险档，可再手工修改。参数里写 {{参数名}} 会从模型传入的工具参数取值。"),
  );
  const fieldOf = (caption, input, wide = false) => {
    const label = el("label", `field${wide ? " wide" : ""}`);
    label.append(el("span", null, caption), input);
    return label;
  };
  // 子命令选择（子命令型 CLI 探测后出现，切换时自动更新参数模板与 schema）
  const subField = el("div", "field wide");
  subField.hidden = true;
  const subSelect = document.createElement("select");
  subField.append(
    el("span", null, "子命令（自动探测）"),
    subSelect,
    el("span", "hint", "切换子命令会自动填充该子命令的参数模板与参数 schema"),
  );
  let probeState = null;
  let probeSubCache = new Map();
  async function applySubcommand(subName) {
    let sub = probeSubCache.get(subName);
    if (!sub) {
      // 超过并发探测上限的子命令：按需探测 `command <sub> --help`
      subSelect.disabled = true;
      try {
        const payload = await api.probeCliTool({ command: cliCommand.value.trim(), args: [subName] });
        sub = { name: subName, description: payload.description || "", args_template: payload.args_template ?? "", params: payload.params ?? { type: "object", properties: {}, required: [] }, flag_count: (payload.flags ?? []).length, help_preview: payload.help_preview || "" };
        probeSubCache.set(subName, sub);
      } catch (error) {
        showNotice(cliNotice, "bad", describeError(error));
        return;
      } finally {
        subSelect.disabled = false;
      }
    }
    cliArgs.value = sub.args_template ?? "";
    cliParams.value = JSON.stringify(
      sub.params ?? { type: "object", properties: {}, required: [] },
      null,
      2,
    );
    if (sub.description) {
      cliDescription.value = sub.description;
    }
    if (sub.help_preview) {
      probePreview.hidden = false;
      probePreview.textContent = sub.help_preview;
    }
  }
  subSelect.addEventListener("change", () => applySubcommand(subSelect.value));

  const cliForm = el("form", "form-grid");
  const cliName = document.createElement("input");
  cliName.type = "text";
  cliName.placeholder = "工具名（如 git-status）";
  const cliCommand = document.createElement("input");
  cliCommand.type = "text";
  cliCommand.placeholder = "可执行文件路径或命令名（如 C:\\Tools\\git.exe 或 git）";
  const browseButton = el("button", null, "选择路径…");
  browseButton.type = "button";
  const probeButton = el("button", null, "自动识别参数与策略");
  probeButton.type = "button";
  const cmdRow = el("div", "form-actions");
  const cmdField = el("div", "field wide");
  const cmdFieldInner = el("div", "composer-actions cli-cmd-row");
  cliCommand.style.flex = "1";
  cliCommand.style.minWidth = "0";
  cmdFieldInner.append(cliCommand, browseButton, probeButton);
  cmdField.append(el("span", null, "命令 / 可执行文件路径"), cmdFieldInner);
  const cliArgs = document.createElement("input");
  cliArgs.type = "text";
  cliArgs.placeholder = "参数模板（空格分隔，支持 {{参数名}} 占位；点「自动识别」自动生成）";
  const cliDescription = document.createElement("input");
  cliDescription.type = "text";
  cliDescription.placeholder = "给模型看的说明（自动识别后可改）";
  const cliRisk = document.createElement("select");
  for (const value of ["low", "medium", "high", "critical"]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = `风险：${value}`;
    cliRisk.append(option);
  }
  cliRisk.value = "medium";
  const cliScope = document.createElement("select");
  for (const value of ["global", "project"]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = value === "global" ? "写到全局" : "写到工作空间（用上面的工作空间目录）";
    cliScope.append(option);
  }
  const cliParams = document.createElement("textarea");
  cliParams.rows = 4;
  cliParams.placeholder = '参数 schema（JSON，可留空 = {"type":"object","properties":{}}）；点「自动识别」自动生成';
  cliForm.append(
    fieldOf("工具名", cliName),
    fieldOf("风险档", cliRisk),
    fieldOf("写到哪", cliScope),
    cmdField,
    subField,
    fieldOf("参数模板（argv）", cliArgs, true),
    fieldOf("说明", cliDescription, true),
    fieldOf("参数 schema", cliParams, true),
  );
  const cliActions = el("div", "form-actions full");
  const cliSave = el("button", "primary", "保存 CLI-tool");
  cliSave.type = "submit";
  cliActions.append(cliSave);
  cliForm.append(cliActions);
  const cliNotice = el("div");
  const probePreview = el("pre", "code-block");
  probePreview.hidden = true;
  cliCard.append(cliForm, cliNotice, probePreview);
  container.append(cliCard);

  // ---------------- MCP ----------------
  const mcpCard = el("section", "card");
  mcpCard.append(el("h3", null, "MCP server（mcp.json，stdio / HTTP / SSE）"));
  mcpCard.append(el("p", "hint", '格式：{"servers":[{"name","command","args","env","risk","enabled"}]}（stdio），或 {"name","url","transport":"http|sse","headers":{...}}（远程）；工具注册名 mcp__<server>__<tool>，每次运行连接一次、结束回收。'));
  const mcpActions = el("div", "form-actions");
  const mcpRefresh = el("button", null, "刷新列表");
  mcpRefresh.type = "button";
  const mcpProbe = el("button", null, "探测启用中的 MCP server（列出工具）");
  mcpProbe.type = "button";
  mcpActions.append(mcpRefresh, mcpProbe);
  const mcpNotice = el("div");
  const mcpGrid = el("div", "tool-grid");
  mcpCard.append(mcpActions, mcpNotice, mcpGrid);
  container.append(mcpCard);

  // ---------------- 自定义工具（HTTP / 脚本） ----------------
  const customCard = el("section", "card");
  customCard.append(el("h3", null, "自定义工具（HTTP / 脚本）"));
  customCard.append(
    el(
      "p",
      "hint",
      "HTTP 工具：URL / headers / body 里写 {{参数名}} 会替换为模型传入的 JSON 参数（URL 自动做 URL 编码）；脚本工具：代码保存为 scripts/<name>.<扩展名>，参数 JSON 通过环境变量 WC_TOOL_ARGS 传入。风险档照常走风险上限/审批门；项目级需先信任工作空间。",
    ),
  );
  const customForm = el("form", "form-grid");
  const customScope = document.createElement("select");
  for (const value of ["global", "project"]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = value === "global" ? "写到全局" : "写到工作空间（用上面的目录）";
    customScope.append(option);
  }
  const customKind = document.createElement("select");
  for (const [value, label] of [
    ["http", "HTTP 请求"],
    ["script", "脚本"],
  ]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = label;
    customKind.append(option);
  }
  const customName = document.createElement("input");
  customName.type = "text";
  customName.placeholder = "工具名（如 weather / my-script）";
  const customDescription = document.createElement("input");
  customDescription.type = "text";
  customDescription.placeholder = "给模型看的说明";
  const customRisk = document.createElement("select");
  for (const value of ["low", "medium", "high", "critical"]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = `风险：${value}`;
    customRisk.append(option);
  }
  customRisk.value = "medium";
  const customTimeout = document.createElement("input");
  customTimeout.type = "number";
  customTimeout.min = "1";
  customTimeout.max = "120";
  customTimeout.value = "30";
  const customParams = document.createElement("textarea");
  customParams.rows = 4;
  customParams.placeholder = '参数 schema（JSON，可留空 = {"type":"object","properties":{}}）';

  const httpFields = el("div", "field wide");
  const httpMethod = document.createElement("select");
  for (const value of ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = value;
    httpMethod.append(option);
  }
  const httpUrl = document.createElement("input");
  httpUrl.type = "text";
  httpUrl.placeholder = "https://example.com/api?q={{city}}";
  const httpHeaders = document.createElement("textarea");
  httpHeaders.rows = 2;
  httpHeaders.placeholder = '请求头 JSON（可留空），如 {"Authorization":"Bearer {{token}}"}';
  const httpBody = document.createElement("textarea");
  httpBody.rows = 3;
  httpBody.placeholder = '请求体模板（可留空），如 {"query":"{{query}}"}';
  httpFields.append(
    fieldOf("HTTP 方法", httpMethod),
    fieldOf("URL", httpUrl, true),
    fieldOf("请求头 JSON", httpHeaders, true),
    fieldOf("请求体模板", httpBody, true),
  );

  const scriptFields = el("div", "field wide");
  const scriptRuntime = document.createElement("select");
  for (const value of ["node", "python", "python3", "powershell", "pwsh", "bash", "sh", "cmd"]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = value;
    scriptRuntime.append(option);
  }
  const scriptCode = document.createElement("textarea");
  scriptCode.rows = 8;
  scriptCode.placeholder = '脚本代码（参数 JSON 在环境变量 WC_TOOL_ARGS 里，如 node: const args = JSON.parse(process.env.WC_TOOL_ARGS || "{}"); console.log(args.x);）';
  scriptFields.append(fieldOf("运行时", scriptRuntime), fieldOf("脚本代码", scriptCode, true));

  function syncCustomKind() {
    httpFields.hidden = customKind.value !== "http";
    scriptFields.hidden = customKind.value !== "script";
  }
  customKind.addEventListener("change", syncCustomKind);
  syncCustomKind();

  const customActions = el("div", "form-actions");
  const customSave = el("button", "primary", "保存自定义工具");
  customSave.type = "submit";
  customActions.append(customSave);
  customForm.append(
    fieldOf("写到哪", customScope),
    fieldOf("类型", customKind),
    fieldOf("工具名", customName),
    fieldOf("说明", customDescription, true),
    fieldOf("风险档", customRisk),
    fieldOf("超时（秒）", customTimeout),
    fieldOf("参数 schema", customParams, true),
    httpFields,
    scriptFields,
    customActions,
  );
  const customNotice = el("div");
  const customList = el("div");
  customCard.append(customForm, customNotice, customList);
  container.append(customCard);

  function renderCustomTools(entries) {
    customList.textContent = "";
    if (entries.length === 0) {
      customList.append(el("div", "empty", "还没有自定义工具。"));
      return;
    }
    for (const entry of entries) {
      const row = el("div", "profile-row");
      const summary =
        entry.kind === "http"
          ? `${entry.method || "GET"} ${entry.url || ""}`
          : `${entry.runtime || ""} ${entry.file || ""}${entry.script_missing ? "（脚本文件缺失）" : ""}`;
      const info = el("div");
      info.style.flex = "1";
      info.append(
        el("div", null, `${entry.name}（${entry.kind === "http" ? "HTTP" : "脚本"} · ${entry.source === "project" ? "项目" : "全局"} · 风险 ${entry.risk}）`),
        el("div", "hint", `${summary}${entry.active ? "" : " · 项目未信任，未生效"}${entry.enabled ? "" : " · 已停用"}`),
      );
      const remove = el("button", null, "删除");
      remove.type = "button";
      remove.addEventListener("click", async () => {
        if (!window.confirm(`确认删除自定义工具「${entry.name}」（${entry.source === "project" ? "项目" : "全局"}）？`)) return;
        try {
          await api.deleteCustomTool(
            entry.name,
            entry.source === "project" ? "project" : "global",
            entry.source === "project" ? cwdInput.value.trim() || undefined : undefined,
          );
          showNotice(customNotice, "ok", `已删除「${entry.name}」。`);
          await loadTools();
        } catch (error) {
          showNotice(customNotice, "bad", describeError(error));
        }
      });
      row.append(info, remove);
      customList.append(row);
    }
  }

  customForm.addEventListener("submit", async (event) => {
    event.preventDefault();
    const body = {
      name: customName.value.trim(),
      kind: customKind.value,
      scope: customScope.value,
      description: customDescription.value.trim() || undefined,
      risk: customRisk.value,
      timeout_seconds: Number(customTimeout.value || 30),
      cwd: customScope.value === "project" ? cwdInput.value.trim() || undefined : undefined,
    };
    try {
      const paramsText = customParams.value.trim();
      if (paramsText) {
        body.params = JSON.parse(paramsText);
      }
      if (customKind.value === "http") {
        body.method = httpMethod.value;
        body.url = httpUrl.value.trim();
        const headersText = httpHeaders.value.trim();
        if (headersText) {
          body.headers = JSON.parse(headersText);
        }
        if (httpBody.value.trim()) {
          body.body = httpBody.value;
        }
      } else {
        body.runtime = scriptRuntime.value;
        body.code = scriptCode.value;
      }
      await api.saveCustomTool(body);
      showNotice(customNotice, "ok", `已保存自定义工具「${body.name}」。`);
      await loadTools();
    } catch (error) {
      showNotice(customNotice, "bad", error instanceof SyntaxError ? `JSON 格式错误：${error.message}` : describeError(error));
    }
  });

  // ---------------- 工具卡片渲染 ----------------
  function buildToolTile(entry) {
    const tile = el("div", `tool-tile${entry.enabled === false ? " disabled" : ""}`);
    const head = el("div", "tool-tile-head");
    const icon = el("span", "tool-icon", (entry.name || "?").slice(0, 2).toUpperCase());
    const name = el("span", "tool-tile-name", entry.name);
    head.append(icon, name);
    if (entry.source) {
      head.append(el("span", "tag", entry.source === "global" ? "全局" : entry.source === "project" ? "项目" : entry.source));
    } else {
      head.append(el("span", "badge", "内置"));
    }
    const riskText = entry.effective_risk || entry.risk || "?";
    head.append(el("span", `badge ${riskText === "high" || riskText === "critical" ? "bad" : ""}`, `风险 ${riskText}`));
    if (entry.approval && entry.approval !== "inherit") {
      head.append(el("span", `badge ${entry.approval === "require" ? "running" : "ok"}`, entry.approval === "require" ? "须审批" : "免审批"));
    }
    tile.append(head);

    tile.append(el("div", "tool-tile-desc", entry.description || "（无说明）"));
    if (entry.command) {
      tile.append(el("div", "tool-tile-cmd", `${entry.command} ${(entry.args ?? []).join(" ")}`.trim()));
    }
    if (entry.active === false) {
      tile.append(el("div", "hint", "项目配置未信任（不加载）"));
    }

    const controls = el("div", "tool-tile-controls");

    // 启用/关闭开关
    const enabledRow = el("div", "row");
    enabledRow.append(el("span", null, "启用"));
    const switchLabel = el("label", "switch");
    const toggle = document.createElement("input");
    toggle.type = "checkbox";
    toggle.checked = entry.enabled !== false;
    const track = el("span", "track");
    switchLabel.append(toggle, track, el("span", null, entry.enabled !== false ? "已启用" : "已关闭"));
    toggle.addEventListener("change", async () => {
      try {
        await api.patchTool(entry.name, { enabled: toggle.checked });
        await loadTools();
        showNotice(gridNotice, "ok", `${entry.name} 已${toggle.checked ? "启用" : "关闭"}`);
      } catch (error) {
        toggle.checked = !toggle.checked;
        showNotice(gridNotice, "bad", describeError(error));
      }
    });
    enabledRow.append(switchLabel);
    controls.append(enabledRow);

    // 审批等级
    const approvalRow = el("div", "row");
    approvalRow.append(el("span", null, "审批"));
    const approvalSelect = document.createElement("select");
    for (const [value, label] of APPROVAL_OPTIONS) {
      const option = document.createElement("option");
      option.value = value;
      option.textContent = label;
      approvalSelect.append(option);
    }
    approvalSelect.value = entry.approval || "inherit";
    approvalSelect.addEventListener("change", async () => {
      try {
        await api.patchTool(entry.name, { approval: approvalSelect.value });
        await loadTools();
        showNotice(gridNotice, "ok", `${entry.name} 审批等级：${approvalSelect.value}`);
      } catch (error) {
        showNotice(gridNotice, "bad", describeError(error));
      }
    });
    approvalRow.append(approvalSelect);
    controls.append(approvalRow);

    // 风险档覆盖
    const riskRow = el("div", "row");
    riskRow.append(el("span", null, "风险档"));
    const riskSelect = document.createElement("select");
    for (const [value, label] of RISK_OPTIONS) {
      const option = document.createElement("option");
      option.value = value;
      option.textContent = label;
      riskSelect.append(option);
    }
    riskSelect.value = entry.policy_risk || "";
    riskSelect.addEventListener("change", async () => {
      try {
        await api.patchTool(entry.name, { risk: riskSelect.value || null });
        await loadTools();
        showNotice(gridNotice, "ok", `${entry.name} 风险档覆盖：${riskSelect.value || "默认"}`);
      } catch (error) {
        showNotice(gridNotice, "bad", describeError(error));
      }
    });
    riskRow.append(riskSelect);
    controls.append(riskRow);

    if (entry.command) {
      const foot = el("div", "tool-tile-foot");
      const remove = el("button", "danger", "删除 CLI-tool");
      remove.addEventListener("click", async () => {
        try {
          await api.deleteCliTool(
            entry.name,
            entry.source,
            entry.source === "project" ? cwdInput.value.trim() : undefined,
          );
          await loadTools();
          showNotice(gridNotice, "ok", `已删除 ${entry.name}`);
        } catch (error) {
          showNotice(gridNotice, "bad", describeError(error));
        }
      });
      foot.append(remove);
      controls.append(foot);
    }

    tile.append(controls);
    return tile;
  }

  async function loadTools() {
    const cwd = cwdInput.value.trim() || undefined;
    try {
      const payload = await api.tools(cwd ? { cwd } : {});
      grid.textContent = "";
      for (const tool of payload.builtin ?? []) {
        grid.append(buildToolTile({ ...tool, source: "builtin" }));
      }
      for (const tool of payload.cli_tools ?? []) {
        grid.append(buildToolTile(tool));
      }
      renderCustomTools(payload.custom_tools ?? []);
      if ((payload.warnings ?? []).length > 0) {
        showNotice(gridNotice, "bad", payload.warnings.join("；"));
      }
    } catch (error) {
      showNotice(gridNotice, "bad", describeError(error));
    }
  }

  async function loadMcp(probe = false) {
    const cwd = cwdInput.value.trim() || undefined;
    try {
      const mcp = await api.mcpServers({ cwd, probe: probe ? "true" : undefined });
      if ((mcp.warnings ?? []).length > 0) {
        showNotice(mcpNotice, "bad", mcp.warnings.join("；"));
      }
      mcpGrid.textContent = "";
      for (const server of mcp.servers ?? []) {
        const tile = el("div", "tool-tile");
        const head = el("div", "tool-tile-head");
        head.append(
          el("span", "tool-icon", server.name.slice(0, 2).toUpperCase()),
          el("span", "tool-tile-name", server.name),
          el("span", "tag", server.source),
          el("span", `badge ${server.active ? "ok" : "running"}`, server.active ? "生效" : "未信任"),
        );
        tile.append(head);
        const commandText =
          server.transport && server.transport !== "stdio"
            ? `${server.transport.toUpperCase()} ${server.url ?? ""}${(server.header_names ?? []).length > 0 ? ` · headers: ${server.header_names.join(", ")}` : ""}`
            : `${server.command} ${(server.args ?? []).join(" ")}`.trim();
        tile.append(el("div", "tool-tile-cmd", commandText));
        if (probe && server.active) {
          const detail = server.probe_error
            ? `探测失败：${server.probe_error}`
            : `工具（${(server.tools ?? []).length}）：${(server.tools ?? []).join("、") || "（无）"}`;
          tile.append(el("div", "tool-tile-desc", detail));
        }
        mcpGrid.append(tile);
      }
      if ((mcp.servers ?? []).length === 0) {
        mcpGrid.append(el("div", "hint", "还没有 MCP server 配置（~/.wind-chalk/mcp.json 或 <cwd>/.wind-chalk/mcp.json）"));
      }
    } catch (error) {
      showNotice(mcpNotice, "bad", describeError(error));
    }
  }

  // ---------------- 事件 ----------------
  browseButton.addEventListener("click", async () => {
    const picked = await pickServerPath({
      kind: "file",
      title: "选择可执行文件（CLI 工具）",
    });
    if (picked) {
      cliCommand.value = picked;
      probeButton.click();
    }
  });

  probeButton.addEventListener("click", async () => {
    const command = cliCommand.value.trim();
    if (!command) {
      showNotice(cliNotice, "bad", "先填或选择命令路径");
      return;
    }
    showNotice(cliNotice, "", "");
    probeButton.disabled = true;
    try {
      const payload = await api.probeCliTool({ command });
      probeState = payload;
      probeSubCache.clear();
      for (const sub of payload.subcommands ?? []) {
        probeSubCache.set(sub.name, sub);
      }
      if (payload.name) {
        cliName.value = payload.name;
      }
      if (payload.description) {
        cliDescription.value = payload.description;
      }
      if (payload.risk) {
        cliRisk.value = payload.risk;
      }
      // 自动生成参数模板（{{参数}} 占位）+ 参数 schema
      cliArgs.value = payload.args_template ?? (payload.args ?? []).join(" ");
      cliParams.value = JSON.stringify(
        payload.params ?? { type: "object", properties: {}, required: [] },
        null,
        2,
      );
      const subs = payload.subcommands ?? [];
      const allSubs = (payload.available_subcommands ?? []).length > 0 ? payload.available_subcommands : subs;
      subSelect.textContent = "";
      if (allSubs.length > 0) {
        for (const subOption of allSubs) {
          const option = document.createElement("option");
          option.value = subOption.name;
          const cached = probeSubCache.get(subOption.name);
          const extra = cached ? `（${cached.flag_count ?? 0} 个参数）` : "（切换时探测）";
          option.textContent = `${subOption.name} — ${String(subOption.description || "").slice(0, 48)}${extra}`;
          subSelect.append(option);
        }
        const defaultSub =
          payload.default_subcommand && allSubs.some((subOption) => subOption.name === payload.default_subcommand)
            ? payload.default_subcommand
            : allSubs[0].name;
        subSelect.value = defaultSub;
        subField.hidden = false;
        await applySubcommand(defaultSub);
      } else {
        subField.hidden = true;
      }
      const flags = payload.flags ?? [];
      const templateText = payload.args_template || "（无必需参数）";
      showNotice(
        cliNotice,
        "ok",
        `已识别：${payload.name}（风险 ${payload.risk}，参数 ${flags.length} 个${
          allSubs.length > 0
            ? `，子命令 ${subs.length}/${payload.subcommands_total ?? allSubs.length}`
            : ""
        }；参数模板：${templateText}）`,
      );
      probePreview.hidden = !payload.help_preview;
      probePreview.textContent = payload.help_preview || "";
    } catch (error) {
      probePreview.hidden = true;
      showNotice(cliNotice, "bad", describeError(error));
    } finally {
      probeButton.disabled = false;
    }
  });

  cliForm.addEventListener("submit", async (event) => {
    event.preventDefault();
    const scope = cliScope.value;
    const body = {
      name: cliName.value.trim(),
      command: cliCommand.value.trim(),
      args: cliArgs.value.split(/\s+/).filter(Boolean),
      description: cliDescription.value.trim() || undefined,
      risk: cliRisk.value,
      scope,
      cwd: scope === "project" ? cwdInput.value.trim() : undefined,
    };
    const paramsText = cliParams.value.trim();
    if (paramsText) {
      try {
        body.params = JSON.parse(paramsText);
      } catch (error) {
        showNotice(cliNotice, "bad", `参数 schema 不是合法 JSON: ${error.message}`);
        return;
      }
    }
    try {
      await api.saveCliTool(body);
      cliName.value = "";
      cliDescription.value = "";
      cliArgs.value = "";
      cliParams.value = "";
      probeState = null;
      subField.hidden = true;
      probePreview.hidden = true;
      await loadTools();
      showNotice(cliNotice, "ok", "已保存 CLI-tool");
    } catch (error) {
      showNotice(cliNotice, "bad", describeError(error));
    }
  });

  refreshAll.addEventListener("click", () => {
    loadTools();
    loadMcp(false);
  });
  mcpRefresh.addEventListener("click", () => loadMcp(false));
  mcpProbe.addEventListener("click", () => loadMcp(true));
  cwdInput.addEventListener("change", () => {
    loadTools();
    loadMcp(false);
  });

  loadTools();
  loadMcp(false);
  return () => {};
}
