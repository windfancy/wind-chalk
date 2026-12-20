/* 通用设置页：
 * - 数据库路径与迁移（当前生效路径 + 系统保存对话框选新位置 + 迁移数据 + 写 config.json db_path）
 * - 全部设置项的注册表视图（按主题分组）；常用项另有专用页
 */

import { api } from "../api.js";
import { renderSettingsSections } from "./settings_form.js";
import { describeError, el, pickServerPath, preparePage, showNotice } from "./ui.js";

export function mountSettings(root) {
  const container = preparePage(
    root,
    "通用设置",
    "数据库路径与数据迁移，以及全部设置项的注册表视图（默认值 / 校验范围由后端 registry 给出）。常用项已拆到专用页：模型、工具、审批与安全、提示资源、管理器与预算。",
  );

  mountDatabaseCard(container);

  const groups = [
    { title: "工作空间", prefixes: ["workspace."] },
    { title: "子代理", prefixes: ["subagents."] },
    { title: "上下文压缩", prefixes: ["context."] },
    { title: "限额与预算", prefixes: ["limits."] },
    { title: "工具与审批", prefixes: ["tools."] },
    { title: "通知", prefixes: ["notify."] },
    { title: "模型记录", prefixes: ["llm.records."] },
    { title: "循环与升级", prefixes: ["loop.", "escalation."] },
    { title: "记忆与提示资源", prefixes: ["memory.", "prompts."] },
    { title: "规划 / 评估 / 执行器", prefixes: ["planning.", "judge.", "executor."] },
  ];
  const known = groups.flatMap((group) => group.prefixes);
  const sections = groups.concat([
    {
      title: "其他设置",
      match: (item) => !known.some((prefix) => item.key.startsWith(prefix)),
    },
  ]);
  renderSettingsSections(container, sections);
  return () => {};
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
