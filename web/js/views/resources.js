/* 提示资源页（0.3.4）：skills / prompt-templates 的查看、编辑、启停、删除与新增。
 * - 内置技能（编译进二进制）：可查看正文、启用/停用，不可修改/删除；
 * - 手动技能（global / project）：可查看、修改、启用/停用、删除。 */

import { api } from "../api.js";
import { describeError, el, pickServerPath, preparePage, showNotice } from "./ui.js";

export function mountResources(root) {
  const container = preparePage(
    root,
    "提示资源",
    "skills 与 prompt-templates 是提示资源：只作方法与风格参考，不进工具注册表、不参与风险门、不赋予执行权限。内置技能可查看与启停；手动技能可查看、编辑、启停、删除。工作空间（项目级）资源需先信任目录。",
  );

  // ---------------- 工作空间作用域 ----------------
  const scopeCard = el("section", "card");
  scopeCard.append(el("h3", null, "工作空间作用域"));
  const cwdInput = document.createElement("input");
  cwdInput.type = "text";
  cwdInput.placeholder = "工作空间目录（留空只看全局与内置）";
  cwdInput.readOnly = true;
  const cwdPick = el("button", null, "选择目录…");
  cwdPick.type = "button";
  const cwdClear = el("button", null, "清空");
  cwdClear.type = "button";
  const cwdRow = el("div", "composer-actions");
  cwdRow.append(cwdInput, cwdPick, cwdClear);
  scopeCard.append(cwdRow);
  container.append(scopeCard);
  cwdPick.addEventListener("click", async () => {
    const picked = await pickServerPath({ kind: "dir", title: "选择工作空间（项目）目录" });
    if (picked) {
      cwdInput.value = picked;
      load();
    }
  });
  cwdClear.addEventListener("click", () => {
    cwdInput.value = "";
    load();
  });

  // ---------------- 列表 ----------------
  const listCard = el("section", "card");
  listCard.append(el("h3", null, "已发现的提示资源"));
  const list = el("div");
  const listNotice = el("div");
  listCard.append(list, listNotice);
  container.append(listCard);

  // ---------------- 查看 / 编辑 ----------------
  const detailCard = el("section", "card");
  detailCard.hidden = true;
  const detailTitle = el("h3", null, "资源内容");
  const detailMeta = el("div", "hint");
  const detailContent = document.createElement("textarea");
  detailContent.rows = 14;
  const detailActions = el("div", "form-actions");
  const saveButton = el("button", "primary", "保存修改");
  saveButton.type = "button";
  const closeButton = el("button", null, "关闭");
  closeButton.type = "button";
  detailActions.append(saveButton, closeButton);
  const detailNotice = el("div");
  detailCard.append(detailTitle, detailMeta, detailContent, detailActions, detailNotice);
  container.append(detailCard);
  let currentResource = null;

  async function openResource(resource) {
    const cwd = cwdInput.value.trim() || undefined;
    try {
      const payload =
        resource.kind === "skill"
          ? await api.getSkill(resource.name, resource.source, cwd)
          : await api.getTemplate(resource.name, resource.source, cwd);
      const detail = payload.resource ?? {};
      currentResource = detail;
      detailCard.hidden = false;
      detailTitle.textContent = `${resource.kind === "skill" ? "技能" : "模板"}：${detail.name}`;
      detailMeta.textContent = `来源：${detail.source}${detail.editable ? "" : " · 内置不可修改（可启停）"} · 路径：${detail.path} · ${detail.enabled ? "已启用" : "已停用"}${detail.trusted === false ? " · 未信任项目资源" : ""}`;
      detailContent.value = detail.content ?? "";
      detailContent.readOnly = !detail.editable;
      saveButton.hidden = !detail.editable;
      showNotice(detailNotice, "", "");
      detailCard.scrollIntoView({ behavior: "smooth", block: "start" });
    } catch (error) {
      showNotice(listNotice, "bad", describeError(error));
    }
  }

  saveButton.addEventListener("click", async () => {
    if (!currentResource?.editable) return;
    const cwd = cwdInput.value.trim() || undefined;
    try {
      const body = { content: detailContent.value, scope: currentResource.source, cwd };
      if (currentResource.kind === "skill") {
        await api.updateSkill(currentResource.name, body);
      } else {
        await api.updateTemplate(currentResource.name, body);
      }
      showNotice(detailNotice, "ok", "已保存修改（项目级内容改动后需重新信任目录）");
      await load();
    } catch (error) {
      showNotice(detailNotice, "bad", describeError(error));
    }
  });

  closeButton.addEventListener("click", () => {
    detailCard.hidden = true;
    currentResource = null;
  });

  function render(resources) {
    list.textContent = "";
    if (!resources || resources.length === 0) {
      list.append(el("div", "empty", "还没有提示资源"));
      return;
    }
    for (const resource of resources) {
      const row = el("div", "profile-row");
      const label = el("strong", "name", `${resource.kind === "skill" ? "技能" : "模板"}：${resource.name}`);
      const source = el("span", "tag", resource.source === "builtin" ? "内置" : resource.source === "global" ? "全局" : "项目");
      const active = el(
        "span",
        `badge ${resource.active ? "ok" : "running"}`,
        resource.active
          ? resource.enabled === false
            ? "已停用"
            : "生效"
          : resource.enabled === false
            ? "已停用"
            : resource.trusted === false
              ? "未信任（不加载）"
              : "未生效",
      );
      const desc = el("span", "hint", resource.description || "（无说明）");
      desc.style.flex = "1";
      desc.style.minWidth = "160px";

      const viewButton = el("button", null, "查看");
      viewButton.type = "button";
      viewButton.addEventListener("click", () => openResource(resource));

      const toggleButton = el("button", null, resource.enabled === false ? "启用" : "停用");
      toggleButton.type = "button";
      toggleButton.title = "启用/停用该提示资源（停用后不参与注入与路由）";
      toggleButton.addEventListener("click", async () => {
        const cwd = cwdInput.value.trim() || undefined;
        const enabled = resource.enabled === false;
        try {
          if (resource.kind === "skill") {
            await api.setSkillEnabled(resource.name, enabled, resource.source, cwd);
          } else {
            await api.setTemplateEnabled(resource.name, enabled, resource.source, cwd);
          }
          showNotice(listNotice, "ok", `已${enabled ? "启用" : "停用"} ${resource.name}`);
          await load();
        } catch (error) {
          showNotice(listNotice, "bad", describeError(error));
        }
      });

      row.append(label, source, active, desc, viewButton, toggleButton);

      if (resource.editable !== false && resource.source !== "builtin") {
        const editButton = el("button", null, "修改");
        editButton.type = "button";
        editButton.addEventListener("click", async () => {
          await openResource(resource);
          detailContent.focus();
        });
        row.append(editButton);
        const remove = el("button", "danger", "删除");
        remove.type = "button";
        remove.addEventListener("click", async () => {
          if (!window.confirm(`确认删除 ${resource.name}？`)) return;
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
        row.append(remove);
      }
      list.append(row);
    }
  }

  async function load() {
    const cwd = cwdInput.value.trim() || undefined;
    try {
      const [skills, templates] = await Promise.all([
        api.skills({ cwd }),
        api.templates({ cwd }),
      ]);
      render([...(skills.resources ?? []), ...(templates.resources ?? [])]);
    } catch (error) {
      showNotice(listNotice, "bad", describeError(error));
    }
  }

  // ---------------- 新增 / 覆盖 ----------------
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
  name.placeholder = "名字（1–48 位字母/数字/_ - .，不能以点开头或含 ..）";
  const scope = document.createElement("select");
  for (const value of ["global", "project"]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = value === "global" ? "全局" : "工作空间（用上面的工作空间目录）";
    scope.append(option);
  }
  const content = document.createElement("textarea");
  content.rows = 6;
  content.placeholder = "---\ndescription: 一句话说明\n---\n正文…";
  form.append(
    fieldOf("类型", kind),
    fieldOf("名字", name),
    fieldOf("写到哪", scope),
    fieldOf("内容", content, true),
  );
  const actions = el("div", "form-actions full");
  const save = el("button", "primary", "保存");
  save.type = "submit";
  actions.append(save);
  const notice = el("div");
  form.append(actions);
  formCard.append(form, notice);
  container.append(formCard);

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const selected = scope.value;
    const body = {
      name: name.value.trim(),
      content: content.value,
      scope: selected,
      cwd: selected === "project" ? cwdInput.value.trim() : undefined,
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
