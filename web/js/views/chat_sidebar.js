/* 工作台侧栏（从 chat.js 拆出）：当前会话 + 历史归档 + 工作空间选择。
 * `createSessionSidebar({ view, titleEl, refreshSessions, onSessionChange, setHint })`
 * 返回 `{ element, renderSessions, refreshArchived }`。
 *
 * 工作空间目录只能从「通用设置 → 工作空间」已绑定的空间下拉选择（不手书路径）。 */

import { api } from "../api.js";
import { el } from "./ui.js";

export function createSessionSidebar({
  view,
  titleEl,
  refreshSessions,
  onSessionChange,
  setHint,
}) {
  // ---------------- 侧栏头部 ----------------
  const sidebar = document.createElement("aside");
  sidebar.className = "sidebar";
  const sidebarHead = document.createElement("div");
  sidebarHead.className = "sidebar-head";
  const newButton = document.createElement("button");
  newButton.textContent = "＋ 新建会话";
  newButton.className = "primary";
  sidebarHead.append(newButton);

  // 工作空间下拉（只列已绑定的工作空间）
  const workdirRow = document.createElement("div");
  workdirRow.className = "workspace-pick";
  workdirRow.append(el("span", "hint", "工作空间（项目目录）"));
  const workspaceSelect = document.createElement("select");
  workspaceSelect.title = "新会话使用的工作空间（在 通用设置 → 工作空间 绑定）";
  const workspaceButtons = el("div", "composer-actions");
  const manageWorkspaceButton = el("button", null, "管理工作空间");
  manageWorkspaceButton.type = "button";
  manageWorkspaceButton.title = "前往 通用设置 → 工作空间 绑定 / 刷新目录";
  manageWorkspaceButton.addEventListener("click", () => {
    window.location.hash = "#/settings";
    setTimeout(() => {
      document.getElementById("workspace-bind-card")?.scrollIntoView({ behavior: "smooth", block: "start" });
    }, 80);
  });
  workspaceButtons.append(manageWorkspaceButton);
  workdirRow.append(workspaceSelect, workspaceButtons);
  let workspaces = [];

  // 资产组多选（新会话授权；可留空，创建后在会话头绑定）
  const assetGroupRow = document.createElement("div");
  assetGroupRow.className = "workspace-pick";
  assetGroupRow.append(el("span", "hint", "资产组（新会话授权，可多选）"));
  const assetGroupSelect = document.createElement("select");
  assetGroupSelect.multiple = true;
  assetGroupSelect.size = 3;
  assetGroupSelect.title = "新会话绑定的资产组（Ctrl/Cmd 多选；留空则先不授权，创建后在会话头绑定）";
  const assetGroupButtons = el("div", "composer-actions");
  const manageAssetsButton = el("button", null, "资产管理");
  manageAssetsButton.type = "button";
  manageAssetsButton.title = "前往 资产管理 页创建/维护资产与资产组";
  manageAssetsButton.addEventListener("click", () => {
    window.location.hash = "#/assets";
  });
  assetGroupButtons.append(manageAssetsButton);
  assetGroupRow.append(assetGroupSelect, assetGroupButtons);

  async function loadAssetGroups() {
    const selected = new Set(
      Array.from(assetGroupSelect.selectedOptions ?? []).map((option) => option.value),
    );
    assetGroupSelect.textContent = "";
    let groups = [];
    try {
      groups = (await api.assetGroups()).groups ?? [];
    } catch (error) {
      setHint(error.message);
    }
    if (groups.length === 0) {
      const option = document.createElement("option");
      option.value = "";
      option.textContent = "（还没有资产组：到资产管理页创建）";
      option.disabled = true;
      option.selected = true;
      assetGroupSelect.append(option);
      assetGroupSelect.disabled = true;
      return;
    }
    assetGroupSelect.disabled = false;
    for (const group of groups) {
      const option = document.createElement("option");
      option.value = group.id;
      option.textContent = `${group.name}（${group.asset_count ?? group.asset_ids?.length ?? 0} 个资产）`;
      if (selected.has(group.id)) option.selected = true;
      assetGroupSelect.append(option);
    }
  }

  async function loadWorkspaces(selectedId) {
    try {
      const payload = await api.workspaces();
      workspaces = payload.workspaces ?? [];
    } catch (error) {
      workspaces = [];
      setHint(error.message);
    }
    const previous = selectedId ?? workspaceSelect.value;
    workspaceSelect.textContent = "";
    if (workspaces.length === 0) {
      const option = document.createElement("option");
      option.value = "";
      option.textContent = "（尚未绑定工作空间：请先到通用设置 → 工作空间绑定）";
      workspaceSelect.append(option);
      workspaceSelect.disabled = true;
      newButton.disabled = true;
      newButton.title = "请先绑定工作空间后才能新建会话";
      return;
    }
    workspaceSelect.disabled = false;
    newButton.disabled = false;
    newButton.title = "";
    const placeholder = document.createElement("option");
    placeholder.value = "";
    placeholder.textContent = "请选择工作空间…";
    workspaceSelect.append(placeholder);
    for (const workspace of workspaces) {
      const option = document.createElement("option");
      option.value = String(workspace.id);
      option.textContent = `${workspace.name}（${workspace.root_path}）${workspace.exists ? "" : " ⚠目录缺失"}`;
      workspaceSelect.append(option);
    }
    if (previous && workspaces.some((item) => String(item.id) === String(previous))) {
      workspaceSelect.value = String(previous);
    } else if (workspaces.length === 1 && !previous) {
      workspaceSelect.value = String(workspaces[0].id);
    }
  }

  newButton.addEventListener("click", async () => {
    try {
      const workspaceId = workspaceSelect.value ? Number(workspaceSelect.value) : undefined;
      if (!workspaceId) {
        setHint("请先选择工作空间（没有绑定则到通用设置 → 工作空间绑定）");
        return;
      }
      const assetGroupIds = Array.from(assetGroupSelect.selectedOptions ?? [])
        .map((option) => option.value)
        .filter(Boolean);
      const payload = await api.createSession({
        workspace_id: workspaceId,
        asset_group_ids: assetGroupIds,
      });
      for (const option of assetGroupSelect.options) option.selected = false;
      await refreshSessions();
      onSessionChange(payload.session.id);
    } catch (error) {
      setHint(error.message);
    }
  });

  // ---------------- 当前会话 / 历史归档 ----------------
  const sessionList = el("ul", "sessions");
  const archivedTitle = el("div", "session-section-title");
  const archivedLabel = el("span", null, "历史归档");
  const archivedToggle = el("button");
  archivedToggle.type = "button";
  archivedToggle.textContent = "展开";
  archivedTitle.append(archivedLabel, archivedToggle);
  const archivedList = el("ul", "sessions");
  archivedList.hidden = true;
  let archived = [];
  let archivedLoaded = false;

  sidebar.append(sidebarHead, workdirRow, assetGroupRow, sessionList, archivedTitle, archivedList);

  function sessionButtons(session, { isArchived }) {
    const actions = el("span", "session-actions");
    if (!isArchived) {
      const rename = el("button", null, "✎");
      rename.type = "button";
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
      const archive = el("button", null, "归档");
      archive.type = "button";
      archive.title = "归档会话（移入历史归档，归档后只读）";
      archive.addEventListener("click", async (event) => {
        event.stopPropagation();
        if (!window.confirm("归档后该会话移入「历史归档」并变为只读，可随时恢复。确认归档？")) {
          return;
        }
        try {
          await api.archiveSession(session.id);
          if (session.id === view.sessionId) {
            onSessionChange(null);
          }
          await refreshSessions();
          await refreshArchived();
        } catch (error) {
          setHint(error.message);
        }
      });
      actions.append(rename, archive);
    } else {
      const restore = el("button", null, "恢复");
      restore.type = "button";
      restore.title = "取消归档（恢复为当前会话，可继续对话）";
      restore.addEventListener("click", async (event) => {
        event.stopPropagation();
        try {
          await api.unarchiveSession(session.id);
          await refreshSessions();
          await refreshArchived();
          onSessionChange(session.id);
        } catch (error) {
          setHint(error.message);
        }
      });
      actions.append(restore);
    }
    const remove = el("button", null, "×");
    remove.type = "button";
    remove.title = "删除会话";
    remove.addEventListener("click", async (event) => {
      event.stopPropagation();
      if (!window.confirm(`确认删除会话「${session.title || session.id}」？此操作不可恢复。`)) {
        return;
      }
      try {
        await api.deleteSession(session.id);
        if (session.id === view.sessionId) {
          onSessionChange(null);
        } else {
          await refreshSessions();
          await refreshArchived();
        }
      } catch (error) {
        setHint(error.message);
      }
    });
    actions.append(remove);
    return actions;
  }

  function renderSessionItems(list, sessions, { isArchived, emptyText }) {
    list.textContent = "";
    if (sessions.length === 0) {
      list.append(el("div", "empty", emptyText));
      return;
    }
    for (const session of sessions) {
      const item = document.createElement("li");
      if (session.id === view.sessionId) {
        item.classList.add("active");
      }
      const label = el("span", "title", session.title || session.id);
      label.title = `${session.id}${session.cwd ? `\n${session.cwd}` : ""}`;
      item.append(label);
      if (session.running) {
        const badge = el("span", "badge running", "运行中");
        item.append(badge);
      }
      if (isArchived) {
        item.append(el("span", "badge", "已归档"));
      }
      item.append(sessionButtons(session, { isArchived }));
      item.addEventListener("click", () => onSessionChange(session.id));
      list.append(item);
    }
  }

  function renderSessions() {
    renderSessionItems(sessionList, view.sessions, {
      isArchived: false,
      emptyText: "还没有会话",
    });
  }

  async function refreshArchived() {
    try {
      const payload = await api.listSessions(1, 100);
      archived = payload.sessions ?? [];
      archivedLoaded = true;
    } catch (error) {
      archived = [];
      setHint(error.message);
    }
    if (!archivedList.hidden) {
      renderSessionItems(archivedList, archived, {
        isArchived: true,
        emptyText: "没有历史归档会话",
      });
    }
    archivedLabel.textContent = `历史归档（${archived.length}）`;
  }

  archivedToggle.addEventListener("click", async () => {
    archivedList.hidden = !archivedList.hidden;
    archivedToggle.textContent = archivedList.hidden ? "展开" : "收起";
    if (!archivedList.hidden) {
      if (!archivedLoaded) {
        await refreshArchived();
      }
      renderSessionItems(archivedList, archived, {
        isArchived: true,
        emptyText: "没有历史归档会话",
      });
    }
  });

  loadWorkspaces();
  loadAssetGroups();
  refreshArchived();
  return { element: sidebar, renderSessions, refreshArchived, loadWorkspaces };
}
