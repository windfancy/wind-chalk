/* 设置分组渲染：按 key 前缀/白名单从 /api/settings 取注册表项，渲染成可保存的表单卡片。
 * 0.2.0：搜索过滤、仅看已修改、单项恢复默认（同一容器共用一条工具栏）。 */

import { api } from "../api.js";
import { describeError, el, showNotice } from "./ui.js";

const toolbars = new WeakMap();

function readValue(entry) {
  const { item, input } = entry;
  if (item.kind === "bool") {
    return Boolean(input.checked);
  }
  if (item.kind === "int") {
    const raw = String(input.value).trim();
    if (raw === "") {
      return null;
    }
    const parsed = Number(raw);
    return Number.isFinite(parsed) ? parsed : null;
  }
  return input.value;
}

function buildInput(item) {
  if (item.kind === "bool") {
    const input = document.createElement("input");
    input.type = "checkbox";
    input.checked = Boolean(item.value);
    return input;
  }
  if (item.values && item.values.length > 0) {
    const select = document.createElement("select");
    for (const value of item.values) {
      const option = document.createElement("option");
      option.value = value;
      option.textContent = value;
      select.append(option);
    }
    select.value = item.value ?? item.values[0];
    return select;
  }
  if (item.kind === "int") {
    const input = document.createElement("input");
    input.type = "number";
    if (item.min != null) {
      input.min = item.min;
    }
    if (item.max != null) {
      input.max = item.max;
    }
    input.value = item.value;
    return input;
  }
  if (item.kind === "str" && String(item.value ?? "").length > 60) {
    const textarea = document.createElement("textarea");
    textarea.rows = 4;
    textarea.value = item.value ?? "";
    return textarea;
  }
  const input = document.createElement("input");
  input.type = "text";
  input.value = item.value ?? "";
  return input;
}

function isModified(item) {
  return item.source === "db" || JSON.stringify(item.value) !== JSON.stringify(item.default);
}

function matchSection(item, section) {
  if (section.match && !section.match(item)) {
    return false;
  }
  if (section.excluded && section.excluded.some((prefix) => item.key.startsWith(prefix))) {
    return false;
  }
  if (section.keys) {
    return section.keys.includes(item.key);
  }
  return (section.prefixes ?? []).some(
    (prefix) => item.key === prefix || item.key.startsWith(prefix),
  );
}

function ensureToolbar(container) {
  let state = toolbars.get(container);
  if (state) {
    return state;
  }
  state = { search: "", onlyModified: false, renderers: new Set() };
  toolbars.set(container, state);
  const bar = el("section", "card settings-toolbar");
  const row = el("div", "form-actions");
  const search = document.createElement("input");
  search.type = "text";
  search.placeholder = "搜索设置（键 / 说明）";
  search.addEventListener("input", () => {
    state.search = String(search.value || "").trim().toLowerCase();
    for (const render of state.renderers) {
      render();
    }
  });
  const label = el("label", "field");
  const check = document.createElement("input");
  check.type = "checkbox";
  check.addEventListener("change", () => {
    state.onlyModified = Boolean(check.checked);
    for (const render of state.renderers) {
      render();
    }
  });
  label.append(check, el("span", null, "仅看已修改"));
  row.append(search, label);
  bar.append(row);
  container.append(bar);
  return state;
}

/// 把若干设置分组渲染到 `container` 里；返回 `reload()`（重新拉设置刷新表单）。
///
/// `sections`: `[{ title, hint, keys?, prefixes?, excluded?, match? }]`
export async function renderSettingsSections(container, sections) {
  const state = ensureToolbar(container);
  let items = [];
  const cards = sections.map((section) => {
    const card = el("section", "card");
    card.append(el("h3", null, section.title));
    if (section.hint) {
      card.append(el("p", "hint", section.hint));
    }
    const form = el("form", "form-grid");
    const actions = el("div", "form-actions");
    const save = el("button", "primary", "保存");
    save.type = "submit";
    actions.append(save);
    const notice = el("div");
    form.append(actions);
    card.append(form, notice);
    container.append(card);

    const inputs = new Map();
    form.addEventListener("submit", async (event) => {
      event.preventDefault();
      const patch = {};
      for (const [key, entry] of inputs) {
        const value = readValue(entry);
        if (value !== null && JSON.stringify(value) !== JSON.stringify(entry.item.value)) {
          patch[key] = value;
        }
      }
      try {
        if (Object.keys(patch).length > 0) {
          await api.putSettings(patch);
        }
        showNotice(
          notice,
          "ok",
          Object.keys(patch).length > 0 ? `已保存 ${Object.keys(patch).length} 项` : "没有改动",
        );
        await load();
      } catch (error) {
        showNotice(notice, "bad", describeError(error));
      }
    });
    return { section, card, form, inputs, notice };
  });

  function render() {
    for (const entry of cards) {
      const matched = items
        .filter((item) => matchSection(item, entry.section))
        .filter((item) => {
          if (state.onlyModified && !isModified(item)) {
            return false;
          }
          if (state.search) {
            const haystack = `${item.key} ${item.description || ""}`.toLowerCase();
            if (!haystack.includes(state.search)) {
              return false;
            }
          }
          return true;
        });
      entry.card.hidden = matched.length === 0;
      entry.form.textContent = "";
      entry.inputs.clear();
      for (const item of matched) {
        const wrapper = el("label", "field");
        const caption = el("span", null, item.description || item.key);
        caption.title = item.key;
        const input = buildInput(item);
        if (input.tagName === "TEXTAREA") {
          wrapper.className = "field wide";
        }
        wrapper.append(caption, input);
        if (isModified(item)) {
          const reset = el("button", "danger", "恢复默认");
          reset.type = "button";
          reset.title = `把 ${item.key} 恢复为内置默认值`;
          reset.addEventListener("click", async (event) => {
            event?.preventDefault?.();
            event?.stopPropagation?.();
            try {
              await api.resetSettings([item.key]);
              showNotice(entry.notice, "ok", `已恢复默认：${item.key}`);
              await load();
            } catch (error) {
              showNotice(entry.notice, "bad", describeError(error));
            }
          });
          wrapper.append(reset);
        }
        entry.form.append(wrapper);
        entry.inputs.set(item.key, { item, input });
      }
    }
  }

  async function load() {
    const payload = await api.settings();
    items = payload.items ?? [];
    render();
  }

  state.renderers.add(render);
  await load();
  return load;
}
