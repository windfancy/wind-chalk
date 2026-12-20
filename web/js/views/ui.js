/* 前端小工具：建元素 + 统一页面标题 + 外观/路径选择辅助。 */

import { api } from "../api.js";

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

/// 页面标题区：`<h2>` + 副标题。返回标题块元素。
export function pageHeader(title, subtitle) {
  const head = el("div", "page-head");
  head.append(el("h2", null, title));
  if (subtitle) {
    head.append(el("div", "page-sub", subtitle));
  }
  return head;
}

/// 新建 `<div class="settings">` 容器（撑满内容区、可滚动），写入 root 并返回。
export function preparePage(root, title, subtitle) {
  root.textContent = "";
  const container = el("div", "settings");
  container.append(pageHeader(title, subtitle));
  root.append(container);
  return container;
}

/// 往 notice 容器里放一条提示。
export function showNotice(box, kind, text) {
  box.textContent = "";
  if (!text) {
    return;
  }
  box.append(el("div", `notice ${kind}`, text));
}

/// 把时间（ISO 字符串或毫秒时间戳）格式成本地时间 `HH:MM:SS`；`withDate` 时带 `MM-DD `。
export function formatTime(value, { withDate = false, withYear = false } = {}) {
  if (value === null || value === undefined || value === "") return "";
  const date = typeof value === "number" ? new Date(value) : new Date(String(value));
  if (Number.isNaN(date.getTime())) return String(value);
  const pad = (number) => String(number).padStart(2, "0");
  const time = `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
  if (!withDate && !withYear) return time;
  const datePart = `${pad(date.getMonth() + 1)}-${pad(date.getDate())}`;
  if (withYear) return `${date.getFullYear()}-${datePart} ${time}`;
  return `${datePart} ${time}`;
}

/// 本地日期时间 `YYYY-MM-DD HH:MM:SS`（title 完整展示用）。
export function formatDateTime(value) {
  return formatTime(value, { withDate: true, withYear: true });
}

/// 把接口错误转成可读文本（带字段校验详情）。
export function describeError(error) {
  const problems = error?.problems ?? [];
  if (problems.length > 0) {
    return `校验失败：${problems.map((problem) => `${problem.field}: ${problem.message}`).join("；")}`;
  }
  return error?.message ?? String(error);
}

// ---------------- 外观（主题 / 主色）----------------

export const ACCENT_PRESETS = [
  "#7c5cff",
  "#3b82f6",
  "#22c55e",
  "#f59e0b",
  "#ef4444",
  "#ec4899",
  "#14b8a6",
  "#a855f7",
];

function hexToRgb(hex) {
  const clean = String(hex || "").replace("#", "");
  if (clean.length !== 6) {
    return { r: 124, g: 92, b: 255 };
  }
  return {
    r: parseInt(clean.slice(0, 2), 16),
    g: parseInt(clean.slice(2, 4), 16),
    b: parseInt(clean.slice(4, 6), 16),
  };
}

function mixWithWhite(hex, ratio) {
  const { r, g, b } = hexToRgb(hex);
  const mix = (value) => Math.round(value + (255 - value) * ratio);
  const toHex = (value) => value.toString(16).padStart(2, "0");
  return `#${toHex(mix(r))}${toHex(mix(g))}${toHex(mix(b))}`;
}

/// 应用主题 + 主色到根元素。
export function applyAppearance({ theme, accent }) {
  const root = document.documentElement;
  root.dataset.theme = theme || "dark";
  const color = accent || "#7c5cff";
  root.style.setProperty("--accent", color);
  root.style.setProperty("--accent-2", mixWithWhite(color, 0.35));
  const { r, g, b } = hexToRgb(color);
  root.style.setProperty("--accent-soft", `rgba(${r}, ${g}, ${b}, 0.16)`);
  root.style.setProperty("--body-glow", `rgba(${r}, ${g}, ${b}, 0.12)`);
}

/// 从 localStorage 读取并应用外观（默认：深色 + 紫色）。
export function loadAppearance() {
  let theme = "dark";
  let accent = "#7c5cff";
  try {
    theme = localStorage.getItem("wc.theme") || "dark";
    accent = localStorage.getItem("wc.accent") || "#7c5cff";
  } catch {
    // localStorage 不可用时用默认值
  }
  applyAppearance({ theme, accent });
  return { theme, accent };
}

/// 保存外观到 localStorage 并立即应用。
export function saveAppearance({ theme, accent }) {
  try {
    localStorage.setItem("wc.theme", theme);
    localStorage.setItem("wc.accent", accent);
  } catch {
    // 忽略
  }
  applyAppearance({ theme, accent });
}

/// 重置外观。
export function resetAppearance() {
  try {
    localStorage.removeItem("wc.theme");
    localStorage.removeItem("wc.accent");
  } catch {
    // 忽略
  }
  applyAppearance({ theme: "dark", accent: "#7c5cff" });
}

// ---------------- 路径选择（优先系统原生对话框，失败回退页内目录浏览） ----------------

/// 页内目录/文件浏览器（原生对话框不可用时的回退）。
/// 返回 Promise<string|null>：选中路径或取消（null）。
export function openFsBrowser({ mode = "dir", title = "选择路径", initial = "" } = {}) {
  return new Promise((resolve) => {
    const backdrop = el("div", "modal-backdrop");
    const modal = el("div", "modal");
    const head = el("div", "modal-head");
    head.append(el("h3", null, title));
    const upButton = el("button", null, "上一级");
    upButton.type = "button";
    const closeButton = el("button", null, "取消");
    closeButton.type = "button";
    head.append(upButton, closeButton);
    const pathInput = document.createElement("input");
    pathInput.type = "text";
    pathInput.placeholder = "目录路径（回车跳转）";
    const pickRow = el("div", "form-actions");
    const pickCurrent = el("button", "primary", mode === "dir" ? "选择当前目录" : "选择这个目录里的文件");
    pickCurrent.type = "button";
    pickCurrent.hidden = mode !== "dir";
    pickRow.append(pickCurrent);
    const list = el("div", "fs-list");
    modal.append(head, pathInput, pickRow, list);
    backdrop.append(modal);
    document.body.append(backdrop);

    let current = "";
    let parent = null;
    let currentFiles = [];

    function finish(value) {
      backdrop.remove();
      resolve(value);
    }

    async function load(dir) {
      try {
        const payload = await api.fsList(dir);
        current = payload.path;
        parent = payload.parent;
        currentFiles = payload.entries ?? [];
        pathInput.value = current;
        list.textContent = "";
        if (currentFiles.length === 0) {
          list.append(el("div", "hint", "（空目录）"));
        }
        for (const entry of currentFiles) {
          const row = el("div", "fs-row");
          const kind = el("span", "fs-kind", entry.is_dir ? "▸" : entry.executable ? "▶" : "·");
          const name = el("span", "fs-name", entry.name);
          const size = el(
            "span",
            "fs-size",
            entry.is_dir
              ? "目录"
              : entry.executable
                ? "可执行"
                : `${Math.max(1, Math.round(entry.size / 1024))} KB`,
          );
          row.append(kind, name, size);
          if (entry.is_dir) {
            row.addEventListener("click", () => load(entry.path));
          } else if (mode === "file") {
            row.addEventListener("click", () => finish(entry.path));
          }
          list.append(row);
        }
      } catch (error) {
        list.textContent = "";
        list.append(el("div", "hint", describeError(error)));
      }
    }

    upButton.addEventListener("click", () => {
      if (parent) load(parent);
    });
    closeButton.addEventListener("click", () => finish(null));
    backdrop.addEventListener("click", (event) => {
      if (event.target === backdrop) finish(null);
    });
    pickCurrent.addEventListener("click", () => {
      if (current) finish(current);
    });
    pathInput.addEventListener("keydown", (event) => {
      if (event.key === "Enter") {
        event.preventDefault();
        load(pathInput.value.trim());
      }
    });
    load(initial);
  });
}

/// 选择服务端路径：优先调用操作系统原生对话框（`POST /api/fs/pick`），
/// 不可用时（无桌面环境等）回退到页内浏览器 / 输入框。返回选中路径或 null（取消）。
export async function pickServerPath({ kind = "dir", title, defaultName, initial = "" } = {}) {
  try {
    const payload = await api.pickPath({ kind, title, default_name: defaultName });
    if (payload.cancelled) {
      return null;
    }
    return payload.path || null;
  } catch (error) {
    if (kind === "save") {
      return window.prompt(title || "输入保存路径（绝对路径）", defaultName || "") || null;
    }
    return openFsBrowser({ mode: kind, title: title || "选择路径", initial });
  }
}
