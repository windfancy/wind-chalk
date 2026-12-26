/* 记忆页：L1 会话摘要 / L2 日摘要 / L3 经验层（候选审阅、锚点跳转、实体关系图）。 */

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
  const view = { entries: [], scope: "", status: "", query: "", graph: null, recalls: [], selected: new Set(), hint: "" };

  root.textContent = "";
  const container = document.createElement("div");
  container.className = "settings";
  root.append(container);

  // ---------------- 筛选 + 写一条 ----------------
  const filterCard = document.createElement("section");
  filterCard.className = "card";
  const filterTitle = document.createElement("h3");
  filterTitle.textContent = "记忆（L1 会话摘要 / L2 日摘要 / L3 经验层）";
  const hintLine = document.createElement("p");
  hintLine.className = "hint";
  hintLine.textContent =
    "定位：探索图是资产/事实/证据的唯一事实源；L3 只存可复用经验（工具用法、误报特征、已否定方向、约定），并锚定资产/证据/授权范围，按范围隔离召回与规划注入。长期候选只有「接受」后才参与召回；编辑会转回候选。";
  const navLine = document.createElement("div");
  navLine.className = "composer-actions";
  for (const [label, href] of [
    ["资产—事实关系图", "#/assets"],
    ["任务白板", "#/tasks"],
    ["审批工作台", "#/review"],
  ]) {
    const link = document.createElement("a");
    link.textContent = label;
    link.href = href;
    navLine.append(link);
  }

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

  // 批量操作（候选审阅）：勾选条目后一次接受/拒绝/删除。
  const bulkRow = document.createElement("div");
  bulkRow.className = "form-actions";
  const selectedInfo = document.createElement("span");
  selectedInfo.className = "hint";
  selectedInfo.textContent = "已选 0 条";
  const bulkAccept = document.createElement("button");
  bulkAccept.type = "button";
  bulkAccept.textContent = "批量接受";
  bulkAccept.addEventListener("click", () => runBulk("accept"));
  const bulkReject = document.createElement("button");
  bulkReject.type = "button";
  bulkReject.textContent = "批量拒绝";
  bulkReject.addEventListener("click", () => runBulk("reject"));
  const bulkDelete = document.createElement("button");
  bulkDelete.type = "button";
  bulkDelete.className = "danger";
  bulkDelete.textContent = "批量删除";
  bulkDelete.addEventListener("click", () => {
    if (view.selected.size > 0 && !window.confirm(`确认删除已勾选的 ${view.selected.size} 条记忆？`)) {
      return;
    }
    runBulk("delete");
  });
  bulkRow.append(selectedInfo, bulkAccept, bulkReject, bulkDelete);
  filterRow.append(bulkRow);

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
    navLine,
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

  // ---------------- 最近召回记录 ----------------
  const recallCard = document.createElement("section");
  recallCard.className = "card";
  const recallTitle = document.createElement("h3");
  recallTitle.textContent = "最近召回（注入系统提示的记忆）";
  const recallHint = document.createElement("p");
  recallHint.className = "hint";
  recallHint.textContent =
    "每次运行按相关度/时间衰减从长期记忆里挑出注入块：记录候选数、注入条数与消耗 tokens（新的在前）。";
  const recallBox = document.createElement("div");
  recallBox.className = "rule-list";
  recallCard.append(recallTitle, recallHint, recallBox);
  container.append(recallCard);

  function updateBulkInfo() {
    selectedInfo.textContent = `已选 ${view.selected.size} 条`;
  }

  async function runBulk(action) {
    const ids = [...view.selected];
    if (ids.length === 0) {
      setHint("请先勾选要处理的记忆");
      return;
    }
    try {
      const payload = await api.bulkMemory(ids, action);
      setHint(`批量 ${action}：成功 ${payload.applied ?? 0} 条，失败 ${payload.failed ?? 0} 条`);
      view.selected.clear();
      updateBulkInfo();
      await reload();
    } catch (error) {
      setHint(error.message);
    }
  }

  function renderRecalls() {
    recallBox.textContent = "";
    if (view.recalls.length === 0) {
      const empty = document.createElement("div");
      empty.className = "hint";
      empty.textContent = "还没有召回记录（发送消息触发运行后会出现）";
      recallBox.append(empty);
      return;
    }
    for (const item of view.recalls) {
      const row = document.createElement("div");
      row.className = "rule-row";
      const time = document.createElement("span");
      time.className = "time";
      time.textContent = String(item.created_at ?? "").replace("T", " ").slice(0, 19);
      const detail = document.createElement("div");
      detail.className = "rule-detail";
      const ids = (item.injected_ids ?? []).join(", ") || "（未注入任何记忆）";
      detail.textContent = `查询「${item.query ?? ""}」 · 候选 ${item.candidates_count ?? 0} · 注入 ${item.injected_count ?? 0} 条 · ${item.block_tokens ?? 0} tokens · ${ids}`;
      row.append(time, detail);
      recallBox.append(row);
    }
  }

  async function loadRecalls() {
    try {
      const payload = await api.memoryRecalls({ limit: 30 });
      view.recalls = payload.recalls ?? [];
      renderRecalls();
    } catch (error) {
      recallBox.textContent = "";
      const line = document.createElement("div");
      line.className = "hint";
      line.textContent = `召回记录读取失败：${error.message}`;
      recallBox.append(line);
    }
  }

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
      const pick = document.createElement("input");
      pick.type = "checkbox";
      pick.title = "勾选以批量处理";
      pick.checked = view.selected.has(entry.id);
      pick.addEventListener("change", () => {
        if (pick.checked) {
          view.selected.add(entry.id);
        } else {
          view.selected.delete(entry.id);
        }
        updateBulkInfo();
      });
      head.append(pick);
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
      if (entry.scope_key) {
        const scopeTag = document.createElement("span");
        scopeTag.className = "tag";
        scopeTag.textContent = `授权范围 ${entry.scope_key}`;
        head.append(scopeTag);
      }
      if (Array.isArray(entry.asset_ids) && entry.asset_ids.length > 0) {
        const assetLink = document.createElement("a");
        assetLink.className = "tag";
        assetLink.textContent = `资产 ${entry.asset_ids.join(",")}`;
        assetLink.href = "#/assets";
        head.append(assetLink);
      }
      if (Array.isArray(entry.evidence_ids) && entry.evidence_ids.length > 0) {
        for (const evidenceId of entry.evidence_ids) {
          const evidenceLink = document.createElement("a");
          evidenceLink.className = "evidence-chip";
          evidenceLink.textContent = `证据 ${evidenceId}`;
          evidenceLink.href = `/api/evidence/${encodeURIComponent(evidenceId)}/raw`;
          evidenceLink.target = "_blank";
          evidenceLink.rel = "noopener";
          head.append(evidenceLink);
        }
      }
      if (entry.valid_until) {
        const until = document.createElement("span");
        until.className = "tag";
        until.textContent = `有效至 ${entry.valid_until}`;
        head.append(until);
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
      edit.addEventListener("click", () => {
        if (card.querySelector(".memory-edit-form")) {
          return;
        }
        const form = document.createElement("div");
        form.className = "memory-edit-form form-grid";
        const textLabel = document.createElement("label");
        textLabel.className = "field";
        const textCaption = document.createElement("span");
        textCaption.textContent = "正文";
        const textArea = document.createElement("textarea");
        textArea.rows = 3;
        textArea.value = entry.text;
        textLabel.append(textCaption, textArea);
        const kindLabel = document.createElement("label");
        kindLabel.className = "field";
        const kindCaption = document.createElement("span");
        kindCaption.textContent = "类型";
        const kindSelect = document.createElement("select");
        for (const kind of ["fact", "convention", "habit", "experience", "entity", "relation"]) {
          const option = document.createElement("option");
          option.value = kind;
          option.textContent = kind;
          option.selected = entry.kind === kind;
          kindSelect.append(option);
        }
        kindLabel.append(kindCaption, kindSelect);
        const row = document.createElement("div");
        row.className = "form-actions";
        const save = document.createElement("button");
        save.className = "primary";
        save.textContent = "保存";
        save.addEventListener("click", async () => {
          const next = textArea.value.trim();
          if (!next) {
            setHint("正文不能为空");
            return;
          }
          await act(() => api.editMemory(entry.id, { text: next, kind: kindSelect.value }));
        });
        const cancel = document.createElement("button");
        cancel.textContent = "取消";
        cancel.addEventListener("click", () => form.remove());
        row.append(save, cancel);
        form.append(textLabel, kindLabel, row);
        card.append(form);
        textArea.focus();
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
      const alive = new Set(view.entries.map((entry) => entry.id));
      for (const id of [...view.selected]) {
        if (!alive.has(id)) {
          view.selected.delete(id);
        }
      }
      updateBulkInfo();
      renderList();
      const graph = await api.memoryGraph();
      view.graph = graph;
      renderGraph();
      await loadRecalls();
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
