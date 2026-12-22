/* 通用设置页：
 * - 数据库路径与迁移
 * - 配置导入 / 导出、预设、恢复默认（0.2.0）
 * - 其余未归属专用页的设置项（每个键只在一个页面出现）
 */

import { api } from "../api.js";
import { renderSettingsSections } from "./settings_form.js";
import { describeError, el, pickServerPath, preparePage, showNotice } from "./ui.js";

export function mountSettings(root) {
  const container = preparePage(
    root,
    "通用设置",
    "数据库路径与数据迁移、配置导出/导入/预设，以及未归属专用页的设置项。工具/审批与安全、提示资源、管理器与预算、记忆、子代理等已拆到左侧对应页面。",
  );

  mountDatabaseCard(container);

  // 刷新回调集合：数据卡片操作与设置表单保存/恢复默认后都能互相刷新
  const reloads = [];
  mountDataCard(container, reloads);

  // 已归属专用页的前缀（通用设置页不再重复展示）：
  // - tools.* / loop.* / escalation.*：工具页 / 审批与安全页 / 管理器与预算页
  // - context.compaction.* / limits.* / memory.* / prompts.* / planning.* / judge.* / executor.*：管理器与预算等专用页
  const ownedPrefixes = [
    "tools.",
    "context.compaction.",
    "limits.",
    "memory.",
    "prompts.",
    "planning.",
    "judge.",
    "executor.",
    "loop.",
    "escalation.",
  ];
  const groups = [
    { title: "工作空间", prefixes: ["workspace."] },
    { title: "子代理", prefixes: ["subagents."] },
    { title: "通知", prefixes: ["notify."] },
    { title: "模型记录", prefixes: ["llm.records."] },
  ];
  const known = groups.flatMap((group) => group.prefixes);
  const sections = groups.concat([
    {
      title: "其余设置",
      hint: "未归属专用页的设置项（上下文工具输出折叠等）。已迁移的项请看左侧对应页面。",
      match: (item) =>
        !known.some((prefix) => item.key.startsWith(prefix)) &&
        !ownedPrefixes.some((prefix) => item.key.startsWith(prefix)),
    },
  ]);
  renderSettingsSections(container, sections).then((reload) => reloads.push(reload));
  return () => {};
}

/// 配置导出 / 导入 / 预设 / 全部恢复默认（0.2.0）。`reloads`: 共享刷新回调数组。
function mountDataCard(container, reloads) {
  const card = el("section", "card");
  card.append(el("h3", null, "配置导出 / 导入 / 预设"));
  card.append(
    el(
      "p",
      "hint",
      "导出的是 SQLite 中已修改的设置项（不含模型 profile、密钥、审批/硬拒规则以外的密钥数据）。导入会先全量校验，任一键非法则整体拒绝、零改动；预设只改白名单键，不碰审批/硬拒规则、目标范围、模型与角色绑定。",
    ),
  );
  const notice = el("div");

  // 导出行
  const exportRow = el("div", "form-actions");
  const exportButton = el("button", null, "导出设置（JSON）");
  const resetAllButton = el("button", "danger", "全部恢复默认");
  exportRow.append(exportButton, resetAllButton);
  card.append(exportRow);

  // 导入行
  const importRow = el("div", "form-actions");
  const fileInput = document.createElement("input");
  fileInput.type = "file";
  fileInput.accept = ".json,application/json";
  const modeSelect = document.createElement("select");
  for (const [value, label] of [
    ["merge", "合并（只覆盖文件里的键）"],
    ["replace", "替换（先清空全部设置覆盖）"],
  ]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = label;
    modeSelect.append(option);
  }
  const importButton = el("button", "primary", "导入设置");
  importRow.append(fileInput, modeSelect, importButton);
  card.append(el("div", "hint", "导入文件格式：导出的 JSON（含 settings 字段）或直接的键值对象。"), importRow);

  // 预设行
  const presetRow = el("div", "form-actions");
  const presetSelect = document.createElement("select");
  const previewButton = el("button", null, "预览差异");
  const applyButton = el("button", "primary", "应用预设");
  presetRow.append(presetSelect, previewButton, applyButton);
  const diffBox = el("div", "rule-list");
  card.append(el("div", "hint", "预设（白名单键）"), presetRow, diffBox, notice);
  container.append(card);

  exportButton.addEventListener("click", async () => {
    try {
      const payload = await api.exportSettings();
      const text = JSON.stringify(payload, null, 2);
      const fileName = `wind-chalk-settings-${String(payload.exported_at ?? "").slice(0, 10) || "export"}.json`;
      if (typeof URL !== "undefined" && typeof URL.createObjectURL === "function") {
        const blob = new Blob([text], { type: "application/json" });
        const url = URL.createObjectURL(blob);
        const anchor = document.createElement("a");
        anchor.href = url;
        anchor.download = fileName;
        document.body.append(anchor);
        anchor.click();
        anchor.remove();
        URL.revokeObjectURL(url);
      }
      showNotice(
        notice,
        "ok",
        `已导出 ${Object.keys(payload.settings ?? {}).length} 项配置（${fileName}）`,
      );
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  });

  resetAllButton.addEventListener("click", async () => {
    if (!window.confirm("确认把全部设置项恢复为内置默认？（模型 profile、角色绑定、审批规则不受影响）")) {
      return;
    }
    try {
      await api.resetSettings();
      showNotice(notice, "ok", "已恢复全部默认值");
      await refresh();
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  });

  importButton.addEventListener("click", async () => {
    const file = fileInput.files?.[0];
    if (!file) {
      showNotice(notice, "bad", "请先选择要导入的 JSON 文件");
      return;
    }
    try {
      const text = await file.text();
      const parsed = JSON.parse(text);
      const settings = parsed?.settings ?? parsed;
      if (!settings || typeof settings !== "object" || Array.isArray(settings)) {
        showNotice(notice, "bad", "文件内容需要是 { settings: { key: value } } 或键值对象");
        return;
      }
      const payload = await api.importSettings(settings, modeSelect.value);
      const info = payload.imported ?? {};
      showNotice(notice, "ok", `已导入 ${info.applied ?? Object.keys(settings).length} 项（${info.mode ?? modeSelect.value}）`);
      fileInput.value = "";
      await refresh();
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  });

  presetSelect.addEventListener("change", () => {
    diffBox.textContent = "";
  });

  previewButton.addEventListener("click", async () => {
    const id = presetSelect.value;
    if (!id) {
      return;
    }
    try {
      const payload = await api.applyPreset(id, true);
      renderDiff(payload.changes ?? []);
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  });

  applyButton.addEventListener("click", async () => {
    const id = presetSelect.value;
    if (!id) {
      showNotice(notice, "bad", "请先选择预设");
      return;
    }
    if (!window.confirm(`确认应用预设「${presetSelect.options?.[presetSelect.selectedIndex]?.textContent ?? id}」？`)) {
      return;
    }
    try {
      const payload = await api.applyPreset(id, false);
      showNotice(notice, "ok", `已应用预设 ${id}（变更 ${(payload.changes ?? []).length} 项）`);
      renderDiff(payload.changes ?? []);
      await refresh();
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  });

  async function refresh() {
    for (const reload of reloads) {
      await reload();
    }
  }

  function renderDiff(changes) {
    diffBox.textContent = "";
    if (changes.length === 0) {
      diffBox.append(el("div", "hint", "当前配置与预设一致，无需变更"));
      return;
    }
    for (const change of changes) {
      const row = el("div", "rule-row");
      row.append(
        el("strong", null, change.key),
        el("span", "rule-detail", `${JSON.stringify(change.from)} → ${JSON.stringify(change.to)}`),
      );
      diffBox.append(row);
    }
  }

  // 预设列表
  api
    .settingsPresets()
    .then((payload) => {
      const presets = payload.presets ?? [];
      presetSelect.textContent = "";
      for (const preset of presets) {
        const option = document.createElement("option");
        option.value = preset.id;
        option.textContent = `${preset.name}（${preset.id}）`;
        presetSelect.append(option);
      }
      presetSelect.title = presets.map((preset) => `${preset.id}: ${preset.description ?? ""}`).join("\n");
    })
    .catch((error) => showNotice(notice, "bad", describeError(error)));

  // 复制文件也可以直接经「选择文件」导入；对话框只允许 .json
  fileInput.addEventListener("change", () => {
    showNotice(notice, "", "");
  });
}

/// 数据库路径 + 迁移到新路径（复制 SQLite 快照 + 写 config.json db_path，重启生效）。
function mountDatabaseCard(container) {
  const card = el("section", "card");
  card.append(el("h3", null, "数据库路径与迁移"));
  card.append(
    el(
      "p",
      "hint",
      "当前生效路径由启动参数决定，优先级：--db > 环境变量 WIND_CHALK_DB > config.json 的 db_path > 默认 <主目录>/data/wind-chalk.db。迁移会把当前库的一致性快照复制到新路径（不覆盖已有文件），并把新路径写入 config.json；重启服务后切换。",
    ),
  );

  const info = el("div", "rule-list");
  const currentRow = el("div", "rule-row");
  currentRow.append(el("span", "hint", "当前生效数据库"));
  const currentPath = el("strong", "name", "读取中…");
  currentRow.append(currentPath);
  const homeRow = el("div", "rule-row");
  homeRow.append(el("span", "hint", "主目录"));
  const homePath = el("span", "tag", "读取中…");
  homeRow.append(homePath);
  info.append(currentRow, homeRow);
  card.append(info);

  const form = el("form", "form-grid");
  const field = el("label", "field wide");
  field.append(el("span", null, "新数据库文件位置"));
  const row = el("div", "composer-actions");
  const targetInput = document.createElement("input");
  targetInput.type = "text";
  targetInput.placeholder = "点击「选择新位置…」用系统保存对话框选择（如 D:\\data\\wind-chalk.db）";
  targetInput.readOnly = true;
  const pickButton = el("button", null, "选择新位置…");
  pickButton.type = "button";
  row.append(targetInput, pickButton);
  field.append(row);

  const actions = el("div", "form-actions");
  const migrateButton = el("button", "primary", "迁移数据到新路径");
  migrateButton.type = "submit";
  migrateButton.disabled = true;
  const clearButton = el("button", null, "清空");
  clearButton.type = "button";
  actions.append(migrateButton, clearButton);
  form.append(field, actions);
  const notice = el("div");
  card.append(form, notice);
  container.append(card);

  pickButton.addEventListener("click", async () => {
    const picked = await pickServerPath({
      kind: "save",
      title: "选择新的数据库文件位置",
      defaultName: "wind-chalk.db",
    });
    if (picked) {
      targetInput.value = picked;
      migrateButton.disabled = false;
      showNotice(notice, "", "");
    }
  });

  clearButton.addEventListener("click", () => {
    targetInput.value = "";
    migrateButton.disabled = true;
    showNotice(notice, "", "");
  });

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const target = targetInput.value.trim();
    if (!target) {
      showNotice(notice, "bad", "请先选择新的数据库文件位置");
      return;
    }
    if (!window.confirm(`确认把数据库快照迁移到：\n${target}\n\n会写入 config.json 的 db_path，重启服务后生效。`)) {
      return;
    }
    migrateButton.disabled = true;
    try {
      const payload = await api.migrateDb(target);
      const kb = Math.max(1, Math.round((payload.bytes ?? 0) / 1024));
      showNotice(
        notice,
        "ok",
        `已迁移 ${kb} KB 到 ${payload.path}；已写入 ${payload.config_file}。${payload.restart_required ? "重启服务后生效。" : ""}`,
      );
      targetInput.value = "";
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    } finally {
      migrateButton.disabled = !targetInput.value.trim();
    }
  });

  api
    .health()
    .then((health) => {
      currentPath.textContent = health.paths?.db_file ?? "（未知）";
      homePath.textContent = health.paths?.home ?? "（未知）";
    })
    .catch((error) => {
      currentPath.textContent = "读取失败";
      showNotice(notice, "bad", describeError(error));
    });
}
