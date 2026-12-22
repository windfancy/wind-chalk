/* 公共 DOM 构建层：只用 createElement / textContent 建节点（不使用 innerHTML，免疫 XSS）。
 * 0.2.0 从 views/ui.js 抽出：视图模块与拆分后的子模块统一从这里取基础构件。 */

/// 建元素：`el("span", "badge ok", "文本")`。
export function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) {
    node.className = className;
  }
  if (text !== undefined && text !== null) {
    node.textContent = String(text);
  }
  return node;
}

/// 清空子节点并返回该节点（链式用）。
export function clear(node) {
  node.textContent = "";
  return node;
}

/// 文本节点。
export function text(value) {
  return document.createTextNode(String(value ?? ""));
}

/// 文本输入框。
export function textInput({ placeholder = "", value = "", type = "text", title = "" } = {}) {
  const input = document.createElement("input");
  input.type = type;
  if (placeholder) {
    input.placeholder = placeholder;
  }
  if (title) {
    input.title = title;
  }
  if (value !== undefined && value !== null) {
    input.value = value;
  }
  return input;
}

/// 文本域。
export function textArea({ placeholder = "", value = "", rows = 3 } = {}) {
  const area = document.createElement("textarea");
  area.rows = rows;
  if (placeholder) {
    area.placeholder = placeholder;
  }
  if (value !== undefined && value !== null) {
    area.value = value;
  }
  return area;
}

/// 下拉框：`options` 为 `[{ value, label }]` 或 `[[value, label]]`。
export function select(options, value) {
  const node = document.createElement("select");
  for (const item of options) {
    const [optionValue, label] = Array.isArray(item)
      ? item
      : [item.value, item.label ?? item.value];
    const option = document.createElement("option");
    option.value = optionValue;
    option.textContent = label;
    node.append(option);
  }
  if (value !== undefined && value !== null) {
    node.value = value;
  }
  return node;
}

/// 按钮（默认 `type="button"`，避免在表单里误触发提交）。
export function button(label, { className = "", type = "button", title = "", onClick } = {}) {
  const node = el("button", className, label);
  node.type = type;
  if (title) {
    node.title = title;
  }
  if (typeof onClick === "function") {
    node.addEventListener("click", onClick);
  }
  return node;
}

/// 勾选框。
export function checkbox(checked = false, onChange) {
  const node = document.createElement("input");
  node.type = "checkbox";
  node.checked = Boolean(checked);
  if (typeof onChange === "function") {
    node.addEventListener("change", onChange);
  }
  return node;
}

/// 带说明的字段：`<label class="field"><span>说明</span>控件</label>`。
export function field(caption, control, className = "field") {
  const label = el("label", className);
  label.append(el("span", null, caption), control);
  return label;
}

/// 提示行。
export function hintLine(textValue, className = "hint") {
  return el("div", className, textValue);
}
