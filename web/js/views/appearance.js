/* 外观页：主题（深色/浅色）+ 主色（预设 / 自定义取色），保存在浏览器 localStorage。 */

import {
  ACCENT_PRESETS,
  applyAppearance,
  el,
  loadAppearance,
  preparePage,
  resetAppearance,
  saveAppearance,
} from "./ui.js";

export function mountAppearance(root) {
  const container = preparePage(
    root,
    "外观",
    "界面主题与主色（仅影响当前浏览器，保存在 localStorage）。artex 风格默认深色 + 紫色主色。",
  );

  const state = loadAppearance();

  const card = el("section", "card");
  card.append(el("h3", null, "主题与颜色"));

  const themeRow = el("div", "form-actions");
  const themeLabel = el("span", "hint", "主题");
  const themeSelect = document.createElement("select");
  themeSelect.style.width = "180px";
  for (const [value, label] of [
    ["dark", "深色（默认，artex 风格）"],
    ["light", "浅色"],
  ]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = label;
    themeSelect.append(option);
  }
  themeSelect.value = state.theme;
  themeRow.append(themeLabel, themeSelect);
  card.append(themeRow);

  const accentRow = el("div", "form-actions");
  accentRow.append(el("span", "hint", "主色"));
  const accentInput = document.createElement("input");
  accentInput.type = "color";
  accentInput.value = state.accent;
  accentInput.style.width = "64px";
  accentInput.style.padding = "2px";
  accentRow.append(accentInput);
  const swatches = el("div", "swatches");
  for (const color of ACCENT_PRESETS) {
    const dot = el("button", color === state.accent ? "swatch active" : "swatch");
    dot.type = "button";
    dot.style.background = color;
    dot.title = color;
    dot.addEventListener("click", () => {
      accentInput.value = color;
      apply();
    });
    swatches.append(dot);
  }
  accentRow.append(swatches);
  card.append(accentRow);

  const actions = el("div", "form-actions");
  const resetButton = el("button", null, "恢复默认");
  resetButton.type = "button";
  actions.append(resetButton);
  const hint = el("span", "hint", "切换立即生效，刷新后保留");
  actions.append(hint);
  card.append(actions);
  container.append(card);

  function apply() {
    const theme = themeSelect.value;
    const accent = accentInput.value;
    saveAppearance({ theme, accent });
    for (const node of swatches.children) {
      node.classList.toggle("active", node.title.toLowerCase() === accent.toLowerCase());
    }
  }

  themeSelect.addEventListener("change", apply);
  accentInput.addEventListener("input", apply);
  resetButton.addEventListener("click", () => {
    resetAppearance();
    themeSelect.value = "dark";
    accentInput.value = "#7c5cff";
    applyAppearance({ theme: "dark", accent: "#7c5cff" });
    for (const node of swatches.children) {
      node.classList.toggle("active", node.title === "#7c5cff");
    }
  });

  return () => {};
}
