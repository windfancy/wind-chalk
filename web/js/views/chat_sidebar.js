/* 工作台侧栏（从 chat.js 拆出）：会话列表 + 工作空间目录选择。
 * `createSessionSidebar({ view, titleEl, refreshSessions, onSessionChange, setHint })`
 * 返回 `{ element, renderSessions }`（含新建会话按钮与工作空间目录选择）。 */

import { api } from "../api.js";
import { el, pickServerPath } from "./ui.js";

export function createSessionSidebar({
  view,
  titleEl,
  refreshSessions,
  onSessionChange,
  setHint,
}) {
  // ---------------- 侧栏：会话列表 ----------------
  const sidebar = document.createElement("aside");
  sidebar.className = "sidebar";
  const sidebarHead = document.createElement("div");
  sidebarHead.className = "sidebar-head";
  const newButton = document.createElement("button");
  newButton.textContent = "＋ 新建会话";
  newButton.className = "primary";
  sidebarHead.append(newButton);
  // 工作空间目录（= 项目目录）：新建会话时使用；用系统对话框选择，记住上次选择
  let currentWorkdir = "";
  try {
    currentWorkdir = localStorage.getItem("wc.workdir") || "";
  } catch {
    // 忽略
  }
  const workdirRow = document.createElement("div");
  workdirRow.className = "workspace-pick";
  workdirRow.append(el("span", "hint", "工作空间目录（项目目录）"));
  const workdirButton = el("button");
  workdirButton.type = "button";
  workdirButton.className = "workspace-button";
  const clearWorkdir = el("button", null, "清除");
  clearWorkdir.type = "button";
  function renderWorkdir() {
    workdirButton.textContent = currentWorkdir || "选择工作空间目录…";
    workdirButton.title = currentWorkdir
      ? `${currentWorkdir}（点击重新选择；新建会话生效）`
      : "新建会话的工作空间目录（点击用系统对话框选择）";
    clearWorkdir.hidden = !currentWorkdir;
  }
  workdirButton.addEventListener("click", async () => {
    const picked = await pickServerPath({
      kind: "dir",
      title: "选择工作空间（项目）目录",
    });
    if (!picked) return;
    currentWorkdir = picked;
    try {
      localStorage.setItem("wc.workdir", picked);
    } catch {
      // 忽略
    }
    renderWorkdir();
  });
  clearWorkdir.addEventListener("click", () => {
    currentWorkdir = "";
    try {
      localStorage.removeItem("wc.workdir");
    } catch {
      // 忽略
    }
    renderWorkdir();
  });
  newButton.addEventListener("click", async () => {
    try {
      const cwd = currentWorkdir || undefined;
      const payload = await api.createSession(cwd ? { cwd } : {});
      await refreshSessions();
      onSessionChange(payload.session.id);
    } catch (error) {
      setHint(error.message);
    }
  });
  const workdirButtons = el("div", "composer-actions");
  workdirButtons.append(workdirButton, clearWorkdir);
  workdirRow.append(workdirButtons);
  renderWorkdir();
  const sessionList = document.createElement("ul");
  sessionList.className = "sessions";
  sidebar.append(sidebarHead, workdirRow, sessionList);

  function renderSessions() {
    sessionList.textContent = "";
    if (view.sessions.length === 0) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = "还没有会话";
      sessionList.append(empty);
      return;
    }
    for (const session of view.sessions) {
      const item = document.createElement("li");
      if (session.id === view.sessionId) {
        item.classList.add("active");
      }
      const label = document.createElement("span");
      label.className = "title";
      label.textContent = session.title || session.id;
      label.title = session.id;
      item.append(label);
      if (session.running) {
        const badge = document.createElement("span");
        badge.className = "badge running";
        badge.textContent = "运行中";
        item.append(badge);
      }
      const rename = document.createElement("button");
      rename.textContent = "✎";
      rename.title = "重命名会话";
      rename.addEventListener("click", async (event) => {
        event.stopPropagation();
        const next = window.prompt("会话标题", session.title || "");
        if (next === null || !next.trim()) {
          return;
        }
        try {
          await api.renameSession(session.id, next.trim());
          await refreshSessions();
          if (session.id === view.sessionId) {
            titleEl.textContent = next.trim();
          }
        } catch (error) {
          setHint(error.message);
        }
      });
      item.append(rename);
      const remove = document.createElement("button");
      remove.textContent = "×";
      remove.title = "删除会话";
      remove.addEventListener("click", async (event) => {
        event.stopPropagation();
        try {
          await api.deleteSession(session.id);
          if (session.id === view.sessionId) {
            onSessionChange(null);
          } else {
            await refreshSessions();
          }
        } catch (error) {
          setHint(error.message);
        }
      });
      item.append(remove);
      item.addEventListener("click", () => onSessionChange(session.id));
      sessionList.append(item);
    }
  }
  return { element: sidebar, renderSessions };
}
