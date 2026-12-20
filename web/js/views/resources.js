/* 提示资源页：skills / prompt-templates（全局总是加载；项目级需信任目录）。 */

import { api } from "../api.js";
import { describeError, el, pickServerPath, preparePage, showNotice } from "./ui.js";

export function mountResources(root) {
  const container = preparePage(
    root,
    "提示资源",
    "skills 与 prompt-templates 是提示资源：只作方法与风格参考，不进工具注册表、不参与风险门、不赋予执行权限。全局目录（~/.wind-chalk 下）总是加载；工作空间级（即项目级：<工作空间目录>/.wind-chalk/…）需先在「审批与安全」信任目录，内容改动后旧信任自动失效。",
  );

  const listCard = el("section", "card");
  listCard.append(el("h3", null, "已发现的提示资源"));
  const list = el("div");
  const listNotice = el("div");
  listCard.append(list, listNotice);
  container.append(listCard);

  const formCard = el("section", "card");
  formCard.append(el("h3", null, "新增 / 覆盖"));
  const form = el("form", "form-grid");
  const fieldOf = (caption, input, wide = false) => {
    const label = el("label", `field${wide ? " wide" : ""}`);
    label.append(el("span", null, caption), input);
    return label;
  };
  const kind = document.createElement("select");
  for (const value of ["skill", "template"]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = value === "skill" ? "技能（skill）" : "提示模板（template）";
    kind.append(option);
  }
  const name = document.createElement("input");
  name.type = "text";
  name.placeholder = "名字（字母/数字/_ - .）";
  const scope = document.createElement("select");
  for (const value of ["global", "project"]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = value === "global" ? "全局" : "工作空间（需选择目录）";
    scope.append(option);
  }
  const cwd = document.createElement("input");
  cwd.type = "text";
  cwd.placeholder = "工作空间目录（即项目目录；绝对路径）";
  const cwdPick = el("button", null, "选择目录…");
  cwdPick.type = "button";
  const cwdRow = el("div", "composer-actions");
  cwdRow.append(cwd, cwdPick);
  cwdPick.addEventListener("click", async () => {
    const picked = await pickServerPath({ kind: "dir", title: "选择工作空间（项目）目录" });
    if (picked) cwd.value = picked;
  });
  const content = document.createElement("textarea");
  content.rows = 6;
  content.placeholder = "---\ndescription: 一句话说明\n---\n正文…";
  const cwdField = el("div", "field wide");
  cwdField.append(el("span", null, "工作空间目录（项目目录）"), cwdRow);
  form.append(
    fieldOf("类型", kind),
    fieldOf("名字", name),
    fieldOf("写到哪", scope),
    cwdField,
    fieldOf("内容", content, true),
  );
  const actions = el("div", "form-actions");
  const save = el("button", "primary", "保存");
  save.type = "submit";
  actions.append(save);
  const notice = el("div");
  form.append(actions);
  formCard.append(form, notice);
  container.append(formCard);

  function render(resources) {
    list.textContent = "";
    if (!resources || resources.length === 0) {
      list.append(el("div", "empty", "还没有提示资源"));
      return;
    }
    for (const resource of resources) {
      const row = el("div", "profile-row");
      const label = el("strong", "name", `${resource.kind === "skill" ? "技能" : "模板"}：${resource.name}`);
      const source = el("span", "tag", resource.source);
      const active = el(
        "span",
        `badge ${resource.active ? "ok" : "running"}`,
        resource.active ? "生效" : resource.trusted === false ? "未信任（不加载）" : "未生效",
      );
      const desc = el("span", "hint", resource.description || "（无说明）");
      desc.style.flex = "1";
      const remove = el("button", "danger", "删除");
      remove.addEventListener("click", async () => {
        try {
          if (resource.kind === "skill") {
            await api.deleteSkill(resource.name, resource.source);
          } else {
            await api.deleteTemplate(resource.name, resource.source);
          }
          await load();
          showNotice(listNotice, "ok", `已删除 ${resource.name}`);
        } catch (error) {
          showNotice(listNotice, "bad", describeError(error));
        }
      });
      row.append(label, source, active, desc, remove);
      list.append(row);
    }
  }

  async function load() {
    try {
      const [skills, templates] = await Promise.all([api.skills(), api.templates()]);
      render([...(skills.resources ?? []), ...(templates.resources ?? [])]);
    } catch (error) {
      showNotice(listNotice, "bad", describeError(error));
    }
  }

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const selected = scope.value;
    const body = {
      name: name.value.trim(),
      content: content.value,
      scope: selected,
      cwd: selected === "project" ? cwd.value.trim() : undefined,
    };
    try {
      if (kind.value === "skill") {
        await api.saveSkill(body);
      } else {
        await api.saveTemplate(body);
      }
      name.value = "";
      content.value = "";
      await load();
      showNotice(notice, "ok", "已保存");
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  });

  load();
  return () => {};
}
