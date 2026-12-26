/* 资产管理视图（0.3.5）：全局资产库与资产组（与会话剥离）。
 * 资产设置独立于会话；资产组成组后，由会话头「资产组」按钮绑定实现授权。
 * 会话授权 = 绑定资产组并集 ∪ 本会话新发现的资产。 */

import { api } from "../api.js";
import { describeError, el, formatDateTime, showNotice } from "./ui.js";
import { buildGlobalGraph, createRelationGraph } from "./relation_graph.js";

const ASSET_KINDS = [
  ["domain", "域名"],
  ["subdomain", "子域名"],
  ["ip", "IP"],
  ["service", "服务"],
  ["endpoint", "端点"],
  ["app", "应用"],
];

const FACT_TYPES = [
  ["fingerprint", "指纹"],
  ["port", "端口"],
  ["tech", "技术栈"],
  ["banner", "Banner"],
  ["note", "备注"],
];

function kindLabel(kind) {
  return ASSET_KINDS.find(([value]) => value === kind)?.[1] ?? kind;
}

/// 解析 IPv4 / IPv4 CIDR（单 IP 视为 /32）；非法返回 null。
function parseCidr(text) {
  const raw = String(text ?? "").trim();
  const [ipPart, prefixPart] = raw.includes("/") ? raw.split("/", 2) : [raw, "32"];
  const parts = ipPart.split(".");
  if (parts.length !== 4) return null;
  let ip = 0;
  for (const part of parts) {
    if (!/^\d{1,3}$/.test(part)) return null;
    const value = Number(part);
    if (value > 255) return null;
    ip = ((ip << 8) | value) >>> 0;
  }
  if (!/^\d{1,2}$/.test(prefixPart)) return null;
  const prefix = Number(prefixPart);
  if (prefix > 32) return null;
  const mask = prefix === 0 ? 0 : (0xffffffff << (32 - prefix)) >>> 0;
  return { base: (ip & mask) >>> 0, prefix, mask };
}

/// 资产 IP 值（网段/地址）与搜索关键字（目标 IP 或网段）的匹配（与服务端 ip_matches_query 同口径）。
function ipMatchesQuery(assetValue, needle) {
  const asset = parseCidr(assetValue);
  const target = parseCidr(needle);
  if (!asset || !target) return false;
  if (((target.base & asset.mask) >>> 0) === asset.base) return true;
  return target.prefix < 32 && ((asset.base & target.mask) >>> 0) === target.base;
}

export function mountAssets(root) {
  root.textContent = "";
  const container = el("div", "settings");
  let assets = [];
  let groups = [];
  const expandedFacts = new Set();

  // ---------------- 头部 ----------------
  const head = el("section", "card");
  head.append(el("h3", null, "资产管理（全局资产库 · 资产组）"));
  head.append(
    el(
      "p",
      "hint",
      "资产库独立于会话：在此登记/维护资产与事实并编入资产组；会话通过头部「资产组」按钮绑定资产组获得授权（组内资产可见、可锚定、可引用）。ip 类型支持 IPv4 或 CIDR 网段（如 192.168.1.0/24）：网段内的目标 IP 自动归属该网段资产，无需再逐个新增资产目标。",
    ),
  );
  const actions = el("div", "form-actions");
  const refresh = el("button", null, "刷新");
  refresh.type = "button";
  actions.append(refresh);
  head.append(actions);
  const notice = el("div");
  container.append(head, notice);

  // ---------------- 登记资产 ----------------
  const createCard = el("section", "card");
  createCard.append(el("h3", null, "登记资产（全局）"));
  const createForm = el("form", "form-grid");
  const kindField = el("label", "field");
  const kindSelect = document.createElement("select");
  for (const [value, label] of ASSET_KINDS) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = `${label}（${value}）`;
    kindSelect.append(option);
  }
  kindField.append(el("span", null, "类型"), kindSelect);
  const valueField = el("label", "field wide");
  const valueInput = document.createElement("input");
  valueInput.type = "text";
  valueInput.placeholder = "资产值（域名 / 子域 / IP 或网段如 192.168.1.0/24 / host:port / URL / 应用名）";
  valueField.append(el("span", null, "值 *"), valueInput);
  const labelField = el("label", "field");
  const labelInput = document.createElement("input");
  labelInput.type = "text";
  labelInput.placeholder = "展示名（可选，如 订单接口）";
  labelField.append(el("span", null, "名称"), labelInput);
  const createGroupField = el("label", "field");
  const createGroupSelect = document.createElement("select");
  createGroupField.append(el("span", null, "同时加入资产组（可选）"), createGroupSelect);
  const createActions = el("div", "form-actions full");
  const createButton = el("button", "primary", "＋ 登记资产");
  createButton.type = "submit";
  createActions.append(createButton);
  createForm.append(kindField, valueField, labelField, createGroupField, createActions);
  const createNotice = el("div");
  createCard.append(createForm, createNotice);

  // ---------------- 资产组 ----------------
  const groupCard = el("section", "card");
  groupCard.append(el("h3", null, "资产组"));
  groupCard.append(
    el(
      "p",
      "hint",
      "把相关资产组成一组（同一资产可属于多个组）；在会话头部「资产组」绑定后，绑定该会话即授权组内全部资产。",
    ),
  );
  const groupForm = el("form", "form-grid");
  const groupNameField = el("label", "field");
  const groupNameInput = document.createElement("input");
  groupNameInput.type = "text";
  groupNameInput.placeholder = "资产组名称（唯一，如 内网核心）";
  groupNameField.append(el("span", null, "名称 *"), groupNameInput);
  const groupDescField = el("label", "field wide");
  const groupDescInput = document.createElement("input");
  groupDescInput.type = "text";
  groupDescInput.placeholder = "说明（可选）";
  groupDescField.append(el("span", null, "说明"), groupDescInput);
  const groupFormActions = el("div", "form-actions full");
  const groupCreateButton = el("button", "primary", "＋ 新建资产组");
  groupCreateButton.type = "submit";
  groupFormActions.append(groupCreateButton);
  groupForm.append(groupNameField, groupDescField, groupFormActions);
  const groupList = el("div", "rule-list");
  const groupNotice = el("div");
  groupCard.append(groupForm, groupNotice, groupList);

  // ---------------- 资产库（筛选 + 列表） ----------------
  const listCard = el("section", "card");
  listCard.append(el("h3", null, "资产库"));
  const filterForm = el("form", "form-grid");
  const filterKindField = el("label", "field");
  const filterKind = document.createElement("select");
  const allKind = document.createElement("option");
  allKind.value = "";
  allKind.textContent = "全部类型";
  filterKind.append(allKind);
  for (const [value, label] of ASSET_KINDS) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = `${label}（${value}）`;
    filterKind.append(option);
  }
  filterKindField.append(el("span", null, "类型筛选"), filterKind);
  const filterQueryField = el("label", "field wide");
  const filterQuery = document.createElement("input");
  filterQuery.type = "text";
  filterQuery.placeholder = "搜索资产值 / 名称 / 网段内的目标 IP（输入即筛选）";
  filterQueryField.append(el("span", null, "搜索"), filterQuery);
  const filterActions = el("div", "form-actions");
  const filterButton = el("button", null, "应用筛选");
  filterButton.type = "submit";
  filterActions.append(filterButton);
  filterForm.append(filterKindField, filterQueryField, filterActions);
  const summary = el("p", "hint", "");
  const listBox = el("div", "rule-list");
  const listNotice = el("div");
  listCard.append(filterForm, summary, listBox, listNotice);

  // ---------------- 全局资产关系图 ----------------
  const graphCard = el("section", "card");
  graphCard.append(el("h3", null, "资产—事实—节点/证据关系图（全局）"));
  const graphControls = el("div", "form-actions");
  const graphGroupSelect = document.createElement("select");
  graphGroupSelect.multiple = true;
  graphGroupSelect.size = 3;
  graphGroupSelect.style.minWidth = "240px";
  graphGroupSelect.title = "按授权资产组过滤（可多选；不选 = 全库资产）";
  graphControls.append(
    el("span", "hint", "点选授权资产组过滤（可多选，不选 = 全库资产）"),
    graphGroupSelect,
  );
  const relationGraph = createRelationGraph();
  graphCard.append(graphControls, relationGraph.element);
  graphGroupSelect.addEventListener("change", () => loadGraph());

  container.append(createCard, groupCard, listCard, graphCard);
  root.append(container);

  // ---------------- 工具函数 ----------------
  function assetById(id) {
    return assets.find((asset) => asset.id === id);
  }

  function assetChip(asset) {
    return el(
      "span",
      "asset-chip",
      `${kindLabel(asset.kind)} · ${asset.value}${asset.label ? `（${asset.label}）` : ""}`,
    );
  }

  function renderGroupOptions() {
    const current = createGroupSelect.value;
    createGroupSelect.textContent = "";
    const none = document.createElement("option");
    none.value = "";
    none.textContent = "暂不加入资产组（之后在资产组里编辑成员）";
    createGroupSelect.append(none);
    for (const group of groups) {
      const option = document.createElement("option");
      option.value = group.id;
      option.textContent = `${group.name}（${group.asset_count ?? group.asset_ids?.length ?? 0} 个资产）`;
      createGroupSelect.append(option);
    }
    if (groups.some((group) => group.id === current)) {
      createGroupSelect.value = current;
    }
  }

  // ---------------- 资产组渲染 ----------------
  function openMembersModal(group) {
    const members = new Set(group.asset_ids ?? []);
    const overlay = el("div", "modal-overlay");
    const panel = el("div", "card modal-card");
    panel.append(el("h3", null, `编辑组成员 · ${group.name}`));
    panel.append(
      el(
        "p",
        "hint",
        "勾选属于该资产组的资产；保存后绑定此组的会话自动获得这些资产的授权。资产库为空时请先在「登记资产」登记。",
      ),
    );
    const search = document.createElement("input");
    search.type = "text";
    search.placeholder = "按值 / 名称 / 类型筛选资产";
    panel.append(search);
    const choiceBox = el("div", "rule-list modal-list");
    panel.append(choiceBox);
    const modalNotice = el("div", "hint");

    function renderChoices() {
      choiceBox.textContent = "";
      const needle = search.value.trim().toLowerCase();
      if (assets.length === 0) {
        choiceBox.append(el("div", "hint", "资产库为空：请先在「登记资产」登记资产。"));
        return;
      }
      let shown = 0;
      for (const asset of assets) {
        if (
          needle &&
          !asset.value.toLowerCase().includes(needle) &&
          !(asset.label ?? "").toLowerCase().includes(needle) &&
          !asset.kind.toLowerCase().includes(needle)
        ) {
          continue;
        }
        shown += 1;
        const row = el("label", "asset-check-row");
        const box = document.createElement("input");
        box.type = "checkbox";
        box.checked = members.has(asset.id);
        box.addEventListener("change", () => {
          if (box.checked) members.add(asset.id);
          else members.delete(asset.id);
        });
        row.append(box, el("span", "badge", kindLabel(asset.kind)), el("span", null, asset.value));
        if (asset.label) row.append(el("span", "hint", asset.label));
        choiceBox.append(row);
      }
      if (shown === 0) {
        choiceBox.append(el("div", "hint", "没有匹配的资产"));
      }
    }
    search.addEventListener("input", renderChoices);
    renderChoices();

    const modalActions = el("div", "form-actions");
    const save = el("button", "primary", "保存成员");
    save.type = "button";
    save.addEventListener("click", async () => {
      try {
        const payload = await api.setAssetGroupMembers(group.id, Array.from(members));
        overlay.remove();
        showNotice(
          notice,
          "ok",
          `已更新资产组「${group.name}」（${payload.group?.asset_count ?? members.size} 个资产）`,
        );
        await load();
      } catch (error) {
        modalNotice.textContent = describeError(error);
        modalNotice.style.color = "var(--bad)";
      }
    });
    const cancel = el("button", null, "取消");
    cancel.type = "button";
    cancel.addEventListener("click", () => overlay.remove());
    modalActions.append(save, cancel);
    panel.append(modalNotice, modalActions);
    overlay.append(panel);
    overlay.addEventListener("click", (event) => {
      if (event.target === overlay) overlay.remove();
    });
    document.body.append(overlay);
  }

  function renderGroups() {
    groupList.textContent = "";
    if (groups.length === 0) {
      groupList.append(
        el("div", "hint", "还没有资产组：填写名称点「新建资产组」，再点组上的「编辑成员」勾选资产。"),
      );
      return;
    }
    for (const group of groups) {
      const row = el("div", "rule-row");
      const main = el("div", "rule-main");
      const headRow = el("div", "rule-head");
      headRow.append(
        el("strong", null, group.name),
        el("span", "badge", `${group.asset_count ?? group.asset_ids?.length ?? 0} 个资产`),
      );
      main.append(headRow);
      if (group.description) main.append(el("div", "hint", group.description));
      const members = group.asset_ids ?? [];
      if (members.length === 0) {
        main.append(el("div", "hint", "（还没有成员资产）"));
      } else {
        const chips = el("div", "asset-chips");
        for (const id of members) {
          const asset = assetById(id);
          chips.append(asset ? assetChip(asset) : el("span", "asset-chip", `已删除资产 ${id}`));
        }
        main.append(chips);
      }
      const rowActions = el("div", "form-actions");
      const editMembers = el("button", "primary", "编辑成员");
      editMembers.type = "button";
      editMembers.addEventListener("click", () => openMembersModal(group));
      const rename = el("button", null, "改名称/说明");
      rename.type = "button";
      rename.addEventListener("click", async () => {
        const nextName = window.prompt("资产组名称", group.name);
        if (nextName === null) return;
        const nextDesc = window.prompt("资产组说明（留空清空）", group.description || "");
        if (nextDesc === null) return;
        try {
          await api.updateAssetGroup(group.id, {
            name: nextName.trim(),
            description: nextDesc.trim(),
          });
          showNotice(notice, "ok", `已更新资产组「${nextName.trim()}」`);
          await load();
        } catch (error) {
          showNotice(groupNotice, "bad", describeError(error));
        }
      });
      const remove = el("button", "danger", "删除组");
      remove.type = "button";
      remove.addEventListener("click", async () => {
        if (
          !window.confirm(
            `确认删除资产组「${group.name}」？\n只解除组与成员/会话的绑定，不删除资产本身。`,
          )
        ) {
          return;
        }
        try {
          await api.deleteAssetGroup(group.id);
          showNotice(notice, "ok", `已删除资产组「${group.name}」`);
          await load();
        } catch (error) {
          showNotice(groupNotice, "bad", describeError(error));
        }
      });
      rowActions.append(editMembers, rename, remove);
      main.append(rowActions);
      row.append(main);
      groupList.append(row);
    }
  }

  // ---------------- 资产库渲染 ----------------
  function factsBox(asset) {
    const box = el("div", "asset-facts-box");
    const facts = asset.asset_facts ?? [];
    for (const fact of facts) {
      const factRow = el("div", "profile-row");
      const factName = el("span", "name", `${fact.fact_type}：${fact.value}`);
      const factMeta = el(
        "span",
        "tag",
        [
          fact.evidence_id ? `证据 ${fact.evidence_id}` : null,
          fact.source_tool ? `来源 ${fact.source_tool}` : null,
          fact.created_at ? formatDateTime(fact.created_at) : null,
        ]
          .filter(Boolean)
          .join(" · "),
      );
      const removeFact = el("button", "danger", "删除");
      removeFact.type = "button";
      removeFact.addEventListener("click", async () => {
        try {
          await api.deleteAssetFact(asset.id, fact.id);
          showNotice(listNotice, "ok", `已删除事实「${fact.value}」`);
          await load();
        } catch (error) {
          showNotice(listNotice, "bad", describeError(error));
        }
      });
      factRow.append(factName, factMeta, removeFact);
      box.append(factRow);
    }
    // 追加事实表单
    const factForm = el("form", "form-grid");
    const typeField = el("label", "field");
    const typeSelect = document.createElement("select");
    for (const [value, label] of FACT_TYPES) {
      const option = document.createElement("option");
      option.value = value;
      option.textContent = `${label}（${value}）`;
      typeSelect.append(option);
    }
    typeField.append(el("span", null, "事实类型"), typeSelect);
    const factValueField = el("label", "field wide");
    const factValueInput = document.createElement("input");
    factValueInput.type = "text";
    factValueInput.placeholder = "事实内容（如 nginx/1.24、8080/tcp、PHP 8.2）";
    factValueField.append(el("span", null, "事实内容 *"), factValueInput);
    const evidenceField = el("label", "field");
    const evidenceInput = document.createElement("input");
    evidenceInput.type = "text";
    evidenceInput.placeholder = "证据 id（可选，ev_...）";
    evidenceField.append(el("span", null, "证据"), evidenceInput);
    const factActions = el("div", "form-actions full");
    const addFactButton = el("button", null, "＋ 添加事实");
    addFactButton.type = "submit";
    factActions.append(addFactButton);
    factForm.append(typeField, factValueField, evidenceField, factActions);
    factForm.addEventListener("submit", async (event) => {
      event.preventDefault();
      const factValue = factValueInput.value.trim();
      if (!factValue) {
        showNotice(listNotice, "bad", "请填写事实内容");
        return;
      }
      try {
        await api.addAssetFact(asset.id, {
          fact_type: typeSelect.value,
          value: factValue,
          evidence_id: evidenceInput.value.trim() || undefined,
        });
        expandedFacts.add(asset.id);
        showNotice(listNotice, "ok", `已为 ${asset.value} 添加事实`);
        await load();
      } catch (error) {
        showNotice(listNotice, "bad", describeError(error));
      }
    });
    box.append(factForm);
    return box;
  }

  function renderAsset(asset) {
    const row = el("div", "rule-row");
    const main = el("div", "rule-main");
    const headRow = el("div", "rule-head");
    headRow.append(
      el("span", "badge", kindLabel(asset.kind)),
      el("strong", null, asset.value),
      el("span", "badge", `${asset.facts_count ?? 0} 条事实`),
    );
    if (asset.label) headRow.append(el("span", "hint", asset.label));
    main.append(headRow);

    const groupChips = asset.groups ?? [];
    if (groupChips.length > 0) {
      const chips = el("div", "asset-chips");
      for (const group of groupChips) {
        chips.append(el("span", "asset-chip", `组：${group.name}`));
      }
      main.append(chips);
    }

    const meta = [
      asset.source_tool ? `来源 ${asset.source_tool}` : null,
      asset.created_session_id ? `来源会话 ${asset.created_session_id}` : "资产库手工登记",
      asset.last_seen_at ? `更新 ${formatDateTime(asset.last_seen_at)}` : null,
    ].filter(Boolean);
    main.append(el("div", "hint", meta.join(" · ")));
    if (asset.attributes_json) {
      main.append(el("div", "hint", `属性：${asset.attributes_json}`));
    }

    if (expandedFacts.has(asset.id)) {
      main.append(factsBox(asset));
    }

    const rowActions = el("div", "form-actions");
    const factsButton = el("button", null, expandedFacts.has(asset.id) ? "收起事实" : "事实");
    factsButton.type = "button";
    factsButton.addEventListener("click", () => {
      if (expandedFacts.has(asset.id)) expandedFacts.delete(asset.id);
      else expandedFacts.add(asset.id);
      renderAssets();
    });
    const editButton = el("button", null, "改名称");
    editButton.type = "button";
    editButton.addEventListener("click", async () => {
      const next = window.prompt("新的展示名（留空则清空）", asset.label || "");
      if (next === null) return;
      try {
        await api.updateAsset(asset.id, { label: next.trim() });
        showNotice(listNotice, "ok", `已更新 ${asset.value} 的名称`);
        await load();
      } catch (error) {
        showNotice(listNotice, "bad", describeError(error));
      }
    });
    const removeButton = el("button", "danger", "删除资产");
    removeButton.type = "button";
    removeButton.addEventListener("click", async () => {
      const ok = window.confirm(
        `确认从资产库删除「${asset.kind} · ${asset.value}」？\n会同时清理它的事实、资产组成员、会话发现授权、全部会话的锚点与引用（相关探索事实保留，仅移除该资产引用）。`,
      );
      if (!ok) return;
      try {
        await api.deleteAsset(asset.id);
        showNotice(listNotice, "ok", `已删除资产 ${asset.value}`);
        await load();
      } catch (error) {
        showNotice(listNotice, "bad", describeError(error));
      }
    });
    rowActions.append(factsButton, editButton, removeButton);
    main.append(rowActions);
    row.append(main);
    return row;
  }

  function renderAssets() {
    const kind = filterKind.value;
    const needle = filterQuery.value.trim().toLowerCase();
    const filtered = assets.filter((asset) => {
      if (kind && asset.kind !== kind) return false;
      if (!needle) return true;
      if (asset.value.toLowerCase().includes(needle)) return true;
      if ((asset.label ?? "").toLowerCase().includes(needle)) return true;
      // 掩码模式：搜索 192.168.1.16 命中包含它的 192.168.1.0/24 资产
      return asset.kind === "ip" && ipMatchesQuery(asset.value, needle);
    });
    summary.textContent = `资产库共 ${assets.length} 条 · 当前筛选 ${filtered.length} 条`;
    listBox.textContent = "";
    if (filtered.length === 0) {
      listBox.append(
        el(
          "div",
          "hint",
          assets.length === 0
            ? "资产库为空：可在上方「登记资产」登记，或让模型在会话中用 asset_upsert 登记（会进入资产库并自动授权给该会话）。"
            : "没有符合筛选条件的资产",
        ),
      );
      return;
    }
    for (const asset of filtered) {
      listBox.append(renderAsset(asset));
    }
  }

  function renderGraphGroupOptions() {
    const selected = new Set(
      Array.from(graphGroupSelect.selectedOptions ?? []).map((option) => option.value),
    );
    graphGroupSelect.textContent = "";
    for (const group of groups) {
      const option = document.createElement("option");
      option.value = group.id;
      option.textContent = `${group.name}（${group.asset_ids?.length ?? 0} 项资产）`;
      if (selected.has(group.id)) option.selected = true;
      graphGroupSelect.append(option);
    }
  }

  async function loadGraph() {
    try {
      const selected = Array.from(graphGroupSelect.selectedOptions ?? [])
        .map((option) => option.value)
        .filter(Boolean);
      const payload = await api.assetGraph(selected);
      relationGraph.render(buildGlobalGraph(payload));
    } catch (error) {
      showNotice(notice, "bad", `读取资产关系图失败：${describeError(error)}`);
    }
  }

  async function load() {
    try {
      const payload = await api.assets();
      assets = payload.assets ?? [];
      groups = payload.groups ?? [];
      renderGroupOptions();
      renderGraphGroupOptions();
      renderGroups();
      renderAssets();
      await loadGraph();
    } catch (error) {
      showNotice(notice, "bad", `读取资产库失败：${describeError(error)}`);
    }
  }

  // ---------------- 事件 ----------------
  createForm.addEventListener("submit", async (event) => {
    event.preventDefault();
    const value = valueInput.value.trim();
    if (!value) {
      showNotice(createNotice, "bad", "请填写资产值");
      return;
    }
    try {
      const payload = await api.createAsset({
        kind: kindSelect.value,
        value,
        label: labelInput.value.trim() || undefined,
      });
      const created = payload.asset;
      let groupText = "";
      const groupId = createGroupSelect.value;
      if (groupId && created?.id) {
        const group = groups.find((item) => item.id === groupId);
        if (group) {
          try {
            await api.setAssetGroupMembers(group.id, [
              ...(group.asset_ids ?? []),
              created.id,
            ]);
            groupText = `，并加入资产组「${group.name}」`;
          } catch (error) {
            groupText = `，但加入资产组失败：${describeError(error)}`;
          }
        }
      }
      valueInput.value = "";
      labelInput.value = "";
      showNotice(createNotice, "ok", `已登记资产 ${created?.value ?? value}（加入资产库）${groupText}`);
      await load();
    } catch (error) {
      showNotice(createNotice, "bad", describeError(error));
    }
  });

  groupForm.addEventListener("submit", async (event) => {
    event.preventDefault();
    const name = groupNameInput.value.trim();
    if (!name) {
      showNotice(groupNotice, "bad", "请填写资产组名称");
      return;
    }
    try {
      const payload = await api.createAssetGroup({
        name,
        description: groupDescInput.value.trim() || undefined,
      });
      groupNameInput.value = "";
      groupDescInput.value = "";
      showNotice(groupNotice, "ok", `已新建资产组「${payload.group?.name ?? name}」`);
      await load();
    } catch (error) {
      showNotice(groupNotice, "bad", describeError(error));
    }
  });

  filterForm.addEventListener("submit", (event) => {
    event.preventDefault();
    renderAssets();
  });
  filterKind.addEventListener("change", renderAssets);
  filterQuery.addEventListener("input", renderAssets);
  refresh.addEventListener("click", () => load());

  load();
  return () => {};
}
