/* 记忆页：L1 会话摘要 / L2 日摘要 / L3 长期记忆（候选审阅、写事实、实体关系图）。 */

import { api } from "../api.js";

const SCOPES = [
  { value: "", label: "全部层" },
  { value: "long_term", label: "长期记忆 (L3)" },
  { value: "daily", label: "日摘要 (L2)" },
  { value: "session", label: "会话记忆 (L1)" },
];

const STATUSES = [
  { value: "", label: "全部状态" },
  { value: "candidate", label: "候选（待审阅）" },
  { value: "accepted", label: "已接受" },
  { value: "rejected", label: "已拒绝" },
];

export function mountMemory(root) {
  const view = { entries: [], scope: "", status: "", query: "", graph: null, hint: "" };

  root.textContent = "";
  const container = document.createElement("div");
  container.className = "settings";
  root.append(container);

  // ---------------- 筛选 + 写一条 ----------------
  const filterCard = document.createElement("section");
  filterCard.className = "card";
  const filterTitle = document.createElement("h3");
  filterTitle.textContent = "记忆（L1 会话摘要 / L2 日摘要 / L3 长期记忆）";
  const hintLine = document.createElement("p");
  hintLine.className = "hint";
  hintLine.textContent =
    "一条事实只住一个库：同一句在别的层已有会被拒（请用「移到」换库）。长期候选只有「接受」后才会被召回注入系统提示；编辑长期条目会转回候选。";

  const filterRow = document.createElement("div");
  filterRow.className = "form-actions";
  const scopeSelect = document.createElement("select");
  for (const item of SCOPES) {
    const option = document.createElement("option");
    option.value = item.value;
    option.textContent = item.label;
    scopeSelect.append(option);
  }
  const statusSelect = document.createElement("select");
  for (const item of STATUSES) {
    const option = document.createElement("option");
    option.value = item.value;
    option.textContent = item.label;
    statusSelect.append(option);
  }
  const searchInput = document.createElement("input");
  searchInput.type = "text";
  searchInput.placeholder = "搜索正文 / 实体 / 别名";
  const reloadButton = document.createElement("button");
  reloadButton.textContent = "刷新";
  filterRow.append(scopeSelect, statusSelect, searchInput, reloadButton);

  const rememberForm = document.createElement("form");
  rememberForm.className = "form-grid";
  const textField = document.createElement("label");
  textField.className = "field";
  const textCaption = document.createElement("span");
  textCaption.textContent = "写一条记忆（人工写入直接生效；选长期记忆时默认 fact）";
  const textInput = document.createElement("input");
  textInput.type = "text";
  textInput.placeholder = "例如：本项目提交前先跑 cargo fmt 与 clippy";
  textField.append(textCaption, textInput);
  const kindField = document.createElement("label");
  kindField.className = "field";
  const kindCaption = document.createElement("span");
  kindCaption.textContent = "类型";
  const kindSelect = document.createElement("select");
  for (const kind of ["fact", "convention", "habit", "experience", "entity"]) {
    const option = document.createElement("option");
    option.value = kind;
    option.textContent = kind;
    kindSelect.append(option);
  }
  kindField.append(kindCaption, kindSelect);
  const scopeField = document.createElement("label");
  scopeField.className = "field";
  const scopeCaption = document.createElement("span");
  scopeCaption.textContent = "写到哪一层";
  const targetSelect = document.createElement("select");
  for (const item of SCOPES.slice(1)) {
    const option = document.createElement("option");
    option.value = item.value;
    option.textContent = item.label;
    targetSelect.append(option);
  }
  targetSelect.value = "long_term";
  scopeField.append(scopeCaption, targetSelect);
  const rememberActions = document.createElement("div");
  rememberActions.className = "form-actions";
  const rememberButton = document.createElement("button");
  rememberButton.type = "submit";
  rememberButton.className = "primary";
  rememberButton.textContent = "写入";
  rememberActions.append(rememberButton);
  rememberForm.append(textField, kindField, scopeField, rememberActions);

  const relateRow = document.createElement("form");
  relateRow.className = "form-actions";
  const subjectInput = document.createElement("input");
  subjectInput.placeholder = "主体（实体）";
  const predicateInput = document.createElement("input");
  predicateInput.placeholder = "关系（如 depends-on）";
  const objectInput = document.createElement("input");
  objectInput.placeholder = "对象";
  const relateButton = document.createElement("button");
  relateButton.type = "submit";
  relateButton.textContent = "写关系";
  relateRow.append(subjectInput, predicateInput, objectInput, relateButton);

  const hint = document.createElement("div");
  hint.className = "hint";
  const listBox = document.createElement("div");
  filterCard.append(
    filterTitle,
    hintLine,
    filterRow,
    rememberForm,
    relateRow,
    hint,
    listBox,
  );
  container.append(filterCard);

  // ---------------- 关系图 ----------------
  const graphCard = document.createElement("section");
  graphCard.className = "card";
  const graphTitle = document.createElement("h3");
  graphTitle.textContent = "实体关系图";
  const graphBox = document.createElement("div");
  graphCard.append(graphTitle, graphBox);
  container.append(graphCard);

  function setHint(text) {
    hint.textContent = text || "";
  }

  function renderList() {
    listBox.textContent = "";
    if (view.entries.length === 0) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = "还没有记忆";
      listBox.append(empty);
      return;
    }
    for (const entry of view.entries) {
      const card = document.createElement("div");
      card.className = "tool-card";
      const head = document.createElement("div");
      head.className = "tool-head";
      const scope = document.createElement("span");
      scope.className = "badge";
      scope.textContent = `${entry.scope} · ${entry.kind}`;
      const status = document.createElement("span");
      status.className = `badge ${entry.status === "accepted" ? "ok" : entry.status === "rejected" ? "failed" : "running"}`;
      status.textContent = entry.status;
      const id = document.createElement("span");
      id.className = "tag";
      id.textContent = entry.id;
      head.append(scope, status, id);
      if (entry.day) {
        const day = document.createElement("span");
        day.className = "tag";
        day.textContent = entry.day;
        head.append(day);
      }

      const text = document.createElement("pre");
      text.textContent =
        entry.entity || entry.relation
          ? `${entry.entity ?? ""}${entry.relation ? ` --${entry.relation.predicate}--> ${entry.relation.object}` : ""}\n${entry.text}`
          : entry.text;

      const actions = document.createElement("div");
      actions.className = "composer-actions";
      if (entry.scope === "long_term" && entry.status !== "accepted") {
        const accept = document.createElement("button");
        accept.textContent = "接受";
        accept.className = "primary";
        accept.addEventListener("click", () => act(() => api.acceptMemory(entry.id)));
        actions.append(accept);
      }
      if (entry.scope === "long_term" && entry.status !== "rejected") {
        const reject = document.createElement("button");
        reject.textContent = "拒绝";
        reject.addEventListener("click", () => act(() => api.rejectMemory(entry.id)));
        actions.append(reject);
      }
      const edit = document.createElement("button");
      edit.textContent = "编辑";
      edit.addEventListener("click", async () => {
        const next = window.prompt("新的正文", entry.text);
        if (next === null || next.trim() === "") {
          return;
        }
        await act(() => api.editMemory(entry.id, { text: next.trim() }));
      });
      actions.append(edit);

      const moveSelect = document.createElement("select");
      for (const item of SCOPES.slice(1)) {
        const option = document.createElement("option");
        option.value = item.value;
        option.textContent = `移到 ${item.label}`;
        moveSelect.append(option);
      }
      const moveButton = document.createElement("button");
      moveButton.textContent = "换库";
      moveButton.addEventListener("click", () => act(() => api.moveMemory(entry.id, moveSelect.value)));
      actions.append(moveSelect, moveButton);

      const remove = document.createElement("button");
      remove.textContent = "删除";
      remove.addEventListener("click", () => act(() => api.deleteMemory(entry.id)));
      actions.append(remove);

      card.append(head, text, actions);
      listBox.append(card);
    }
  }

  function renderGraph() {
    graphBox.textContent = "";
    const graph = view.graph;
    if (!graph || ((graph.edges ?? []).length === 0 && (graph.nodes ?? []).length === 0)) {
      const empty = document.createElement("div");
      empty.className = "hint";
      empty.textContent = "还没有实体/关系（用上面的「写关系」，或从记忆里的 entity/relation 条目生成）";
      graphBox.append(empty);
      return;
    }
    const nodesRow = document.createElement("div");
    nodesRow.className = "form-actions";
    for (const node of graph.nodes ?? []) {
      const chip = document.createElement("span");
      chip.className = "badge";
      chip.textContent = node.aliases?.length
        ? `${node.name}（${node.aliases.join("/")}）`
        : node.name;
      nodesRow.append(chip);
    }
    graphBox.append(nodesRow);
    for (const edge of graph.edges ?? []) {
      const line = document.createElement("div");
      line.className = "hint";
      line.textContent = `${edge.subject} --${edge.predicate}--> ${edge.object}（${edge.text}）`;
      graphBox.append(line);
    }
  }

  async function act(action) {
    try {
      await action();
      setHint("");
      await reload();
    } catch (error) {
      setHint(error.message);
    }
  }

  async function reload() {
    try {
      const params = {};
      if (view.scope) {
        params.scope = view.scope;
      }
      if (view.status) {
        params.status = view.status;
      }
      if (view.query) {
        params.q = view.query;
      }
      const payload = await api.memory(params);
      view.entries = payload.entries ?? [];
      renderList();
      const graph = await api.memoryGraph();
      view.graph = graph;
      renderGraph();
    } catch (error) {
      setHint(error.message);
    }
  }

  reloadButton.addEventListener("click", () => {
    view.scope = scopeSelect.value;
    view.status = statusSelect.value;
    view.query = searchInput.value.trim();
    reload();
  });

  rememberForm.addEventListener("submit", async (event) => {
    event.preventDefault();
    const text = textInput.value.trim();
    if (!text) {
      setHint("请填写要记住的内容");
      return;
    }
    const body = { text, scope: targetSelect.value };
    if (targetSelect.value === "long_term") {
      body.kind = kindSelect.value;
    }
    try {
      await api.rememberMemory(body);
      textInput.value = "";
      setHint("已写入");
      await reload();
    } catch (error) {
      setHint(error.message);
    }
  });

  relateRow.addEventListener("submit", async (event) => {
    event.preventDefault();
    try {
      await api.relateMemory({
        subject: subjectInput.value.trim(),
        predicate: predicateInput.value.trim(),
        object: objectInput.value.trim(),
      });
      subjectInput.value = "";
      predicateInput.value = "";
      objectInput.value = "";
      setHint("已写入关系");
      await reload();
    } catch (error) {
      setHint(error.message);
    }
  });

  reload();
  return () => {};
}
