/* 资产—事实—节点/证据关系图（原生 SVG，零第三方依赖）。
 * 统一数据格式：{ nodes: [{id,type,label,kind,status,detail}], edges: [{src,dst,rel,label}], stats }
 * - buildSessionGraph：会话维度（exploration + plan + board）
 * - buildGlobalGraph：全局维度（/api/asset-graph 按资产组过滤）
 * - createRelationGraph：筛选 / 搜索 / 缩放拖拽 / 节点详情 / SVG 导出
 */

const REL_LABELS = {
  yields: "产出",
  proves: "证明",
  covers: "覆盖",
  derived_from: "派生",
  anchors: "锚定",
  has_fact: "指纹",
  user: "用户",
};

const KIND_LABELS = {
  fact: "已确认",
  negative: "已否定",
  finding: "发现",
};

function clip(text, max = 46) {
  const clean = String(text ?? "").replace(/\s+/g, " ").trim();
  return clean.length > max ? `${clean.slice(0, max)}…` : clean;
}

function nodeId(type, key, sessionId = "") {
  return `${type}:${sessionId ? `${sessionId}:` : ""}${key}`;
}

function addNode(map, node) {
  if (!map.has(node.id)) map.set(node.id, node);
}

function addEdge(set, edge) {
  if (!edge.src || !edge.dst || edge.src === edge.dst) return;
  const key = `${edge.src}|${edge.rel}|${edge.dst}`;
  if (!set.has(key)) set.add(key);
}

/** 会话维度：资产 ← 事实/发现 → 计划节点/证据。 */
export function buildSessionGraph(exploration = {}, planPayload = null, board = null, sessionId = "") {
  const nodes = new Map();
  const edgeKeys = new Set();
  const sid = sessionId || exploration.coverage?.assets?.[0]?.session_id || "";
  const mapEnd = (type, id) => {
    if (type === "asset") return nodeId("asset", id);
    if (type === "node") return nodeId("node", id, sid);
    return nodeId("fact", id);
  };
  const coverageAssets = exploration.coverage?.assets ?? [];
  const boardAssets = board?.assets ?? [];
  const assets = coverageAssets.length > 0
    ? coverageAssets
    : boardAssets.map((asset) => ({ ...asset, covered: false }));
  const assetIds = new Set();
  for (const asset of assets) {
    const id = nodeId("asset", asset.id);
    assetIds.add(asset.id);
    addNode(nodes, {
      id,
      type: "asset",
      label: `${asset.kind || "asset"} · ${asset.value || asset.id}`,
      kind: asset.covered ? "covered" : "uncovered",
      session_id: sid,
      detail: {
        标题: asset.label || asset.value,
        类型: asset.kind,
        值: asset.value,
        覆盖: asset.covered ? "已覆盖" : "未覆盖",
        资产ID: asset.id,
        事实数: asset.fact_count ?? asset.facts ?? 0,
        测试节点: Array.isArray(asset.tested_by) ? asset.tested_by.join("、") : "",
      },
      links: [["资产管理", "#/assets"]],
    });
  }
  const facts = exploration.facts ?? [];
  for (const fact of facts) {
    const id = nodeId("fact", fact.id);
    addNode(nodes, {
      id,
      type: "fact",
      label: clip(fact.content, 48),
      kind: fact.kind,
      status: fact.kind,
      session_id: sid,
      detail: {
        类型: KIND_LABELS[fact.kind] ?? fact.kind,
        事实分类: fact.fact_type,
        全文: fact.content,
        来源: fact.source,
        节点: fact.node_key || "",
        资产: (fact.asset_ids ?? []).join("、"),
        证据: (fact.evidence_ids ?? []).join("、"),
        时间: fact.created_at,
      },
      evidence_ids: fact.evidence_ids ?? [],
      links: [["任务白板", "#/tasks"]],
    });
    for (const assetId of fact.asset_ids ?? []) {
      if (assetIds.has(assetId)) {
        addEdge(edgeKeys, { src: id, dst: nodeId("asset", assetId), rel: "anchors" });
      }
    }
    for (const evidenceId of fact.evidence_ids ?? []) {
      const eid = nodeId("evidence", evidenceId);
      addNode(nodes, {
        id: eid,
        type: "evidence",
        label: `证据 ${evidenceId}`,
        kind: "evidence",
        detail: { 证据ID: evidenceId },
        evidence_ids: [evidenceId],
      });
      addEdge(edgeKeys, { src: id, dst: eid, rel: "proves" });
    }
  }
  for (const edge of exploration.edges ?? []) {
    addEdge(edgeKeys, {
      src: mapEnd(edge.src_type, edge.src_id),
      dst: mapEnd(edge.dst_type, edge.dst_id),
      rel: edge.rel,
    });
  }
  for (const anchor of exploration.anchors ?? []) {
    addEdge(edgeKeys, {
      src: mapEnd(anchor.node_type, anchor.node_id),
      dst: nodeId("asset", anchor.asset_id),
      rel: anchor.node_type === "node" ? "covers" : "anchors",
    });
  }
  const planNodes = planPayload?.plan?.nodes ?? [];
  const taskNodes = (board?.tasks ?? []).filter((task) => task.plan_node_key);
  const nodeItems = planNodes.length > 0
    ? planNodes.map((n) => ({ key: n.node_key, title: n.title, status: n.status, description: n.description }))
    : taskNodes.map((t) => ({ key: t.plan_node_key, title: t.title, status: t.status, description: t.description }));
  for (const item of nodeItems) {
    const id = nodeId("node", item.key, sid);
    addNode(nodes, {
      id,
      type: "node",
      label: `${item.key} · ${clip(item.title, 34)}`,
      kind: item.status,
      status: item.status,
      session_id: sid,
      detail: {
        节点: item.key,
        标题: item.title,
        状态: item.status,
        描述: item.description || "",
      },
      links: [["计划/证据", "#/plan"]],
    });
  }
  return {
    nodes: [...nodes.values()],
    edges: [...edgeKeys].map((key) => {
      const [src, rel, dst] = key.split("|");
      return { src, dst, rel, label: REL_LABELS[rel] ?? rel };
    }),
    stats: {
      assets: assets.length,
      facts: facts.length,
      nodes: nodeItems.length,
      evidence: (exploration.facts ?? []).reduce((sum, f) => sum + (f.evidence_ids?.length ?? 0), 0),
    },
  };
}

/** 全局维度：按资产组过滤的资产—资产事实/探索事实—跨会话节点/证据。 */
export function buildGlobalGraph(payload = {}) {
  const nodes = new Map();
  const edgeKeys = new Set();
  const assetIds = new Set((payload.assets ?? []).map((asset) => asset.id));
  const sessions = payload.sessions ?? {};
  for (const asset of payload.assets ?? []) {
    addNode(nodes, {
      id: nodeId("asset", asset.id),
      type: "asset",
      label: `${asset.kind} · ${asset.value}`,
      kind: "asset",
      detail: {
        标题: asset.label || asset.value,
        类型: asset.kind,
        值: asset.value,
        资产ID: asset.id,
        首次登记: asset.first_seen_at,
        最近访问: asset.last_seen_at,
        来源会话: asset.created_session_id || "",
      },
      links: [["资产管理", "#/assets"]],
    });
  }
  for (const fact of payload.asset_facts ?? []) {
    if (!assetIds.has(fact.asset_id)) continue;
    const id = nodeId("afact", fact.id);
    addNode(nodes, {
      id,
      type: "fact",
      label: clip(`${fact.fact_type}: ${fact.value}`, 46),
      kind: "asset_fact",
      session_id: fact.session_id,
      detail: {
        类型: "资产事实",
        字段: fact.fact_type,
        值: fact.value,
        来源工具: fact.source_tool || "",
        来源会话: sessions[fact.session_id]?.title || fact.session_id,
        时间: fact.created_at,
      },
      evidence_ids: fact.evidence_id ? [fact.evidence_id] : [],
    });
    addEdge(edgeKeys, { src: nodeId("asset", fact.asset_id), dst: id, rel: "has_fact" });
    if (fact.evidence_id) {
      const eid = nodeId("evidence", fact.evidence_id);
      addNode(nodes, {
        id: eid,
        type: "evidence",
        label: `证据 ${fact.evidence_id}`,
        kind: "evidence",
        detail: { 证据ID: fact.evidence_id },
        evidence_ids: [fact.evidence_id],
      });
      addEdge(edgeKeys, { src: id, dst: eid, rel: "proves" });
    }
  }
  for (const fact of payload.facts ?? []) {
    const id = nodeId("fact", fact.id);
    addNode(nodes, {
      id,
      type: "fact",
      label: clip(fact.content, 48),
      kind: fact.kind,
      status: fact.kind,
      session_id: fact.session_id,
      detail: {
        类型: KIND_LABELS[fact.kind] ?? fact.kind,
        全文: fact.content,
        来源会话: sessions[fact.session_id]?.title || fact.session_id,
        节点: fact.node_key || "",
        资产: (fact.asset_ids ?? []).join("、"),
        证据: (fact.evidence_ids ?? []).join("、"),
        时间: fact.created_at,
      },
      evidence_ids: fact.evidence_ids ?? [],
      links: fact.session_id ? [["会话计划", `#/plan/${encodeURIComponent(fact.session_id)}`]] : [],
    });
    for (const assetId of fact.asset_ids ?? []) {
      if (assetIds.has(assetId)) {
        addEdge(edgeKeys, { src: id, dst: nodeId("asset", assetId), rel: "anchors" });
      }
    }
    for (const evidenceId of fact.evidence_ids ?? []) {
      const eid = nodeId("evidence", evidenceId);
      addNode(nodes, {
        id: eid,
        type: "evidence",
        label: `证据 ${evidenceId}`,
        kind: "evidence",
        detail: { 证据ID: evidenceId },
        evidence_ids: [evidenceId],
      });
      addEdge(edgeKeys, { src: id, dst: eid, rel: "proves" });
    }
  }
  for (const anchor of payload.anchors ?? []) {
    if (!assetIds.has(anchor.asset_id)) continue;
    if (anchor.node_type === "node") {
      const id = nodeId("node", anchor.node_id, anchor.session_id);
      addNode(nodes, {
        id,
        type: "node",
        label: `${anchor.node_id} · ${sessions[anchor.session_id]?.title || "计划节点"}`,
        kind: "node",
        session_id: anchor.session_id,
        detail: {
          节点: anchor.node_id,
          来源会话: sessions[anchor.session_id]?.title || anchor.session_id,
          会话ID: anchor.session_id,
          时间: anchor.created_at,
        },
        links: [["会话计划", `#/plan/${encodeURIComponent(anchor.session_id)}`]],
      });
      addEdge(edgeKeys, { src: id, dst: nodeId("asset", anchor.asset_id), rel: "covers" });
    } else {
      const id = nodeId("fact", anchor.node_id);
      if (nodes.has(id)) {
        addEdge(edgeKeys, { src: id, dst: nodeId("asset", anchor.asset_id), rel: "anchors" });
      }
    }
  }
  for (const edge of payload.edges ?? []) {
    const sid = edge.session_id;
    const mapEnd = (type, id) => {
      if (type === "asset") return nodeId("asset", id);
      if (type === "node") return nodeId("node", id, sid);
      return nodeId("fact", id);
    };
    const src = mapEnd(edge.src_type, edge.src_id);
    const dst = mapEnd(edge.dst_type, edge.dst_id);
    if (nodes.has(src) && nodes.has(dst)) {
      addEdge(edgeKeys, { src, dst, rel: edge.rel });
    }
  }
  return {
    nodes: [...nodes.values()],
    edges: [...edgeKeys].map((key) => {
      const [src, rel, dst] = key.split("|");
      return { src, dst, rel, label: REL_LABELS[rel] ?? rel };
    }),
    stats: {
      assets: (payload.assets ?? []).length,
      facts: (payload.facts ?? []).length + (payload.asset_facts ?? []).length,
      nodes: [...nodes.values()].filter((n) => n.type === "node").length,
      evidence: [...nodes.values()].filter((n) => n.type === "evidence").length,
    },
  };
}

const SVG_NS = "http://www.w3.org/2000/svg";

function svgEl(name, attrs = {}) {
  const node = document.createElementNS(SVG_NS, name);
  for (const [key, value] of Object.entries(attrs)) {
    node.setAttribute(key, String(value));
  }
  return node;
}

/** 创建关系图组件（含筛选、搜索、缩放拖拽、节点详情、SVG 导出）。 */
export function createRelationGraph() {
  const card = document.createElement("section");
  card.className = "card relation-graph-card";
  const head = document.createElement("div");
  head.className = "form-actions";
  head.append(document.createElement("strong"));
  const statLine = document.createElement("span");
  statLine.className = "hint";
  head.append(statLine);

  const filterSelect = document.createElement("select");
  for (const [value, label] of [
    ["all", "全部"],
    ["finding", "仅发现"],
    ["negative", "仅否定"],
    ["uncovered", "仅未覆盖资产"],
  ]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = label;
    filterSelect.append(option);
  }
  const search = document.createElement("input");
  search.type = "search";
  search.placeholder = "搜索节点 / 事实关键字";
  search.style.minWidth = "180px";
  const zoomIn = document.createElement("button");
  zoomIn.type = "button";
  zoomIn.textContent = "＋";
  zoomIn.title = "放大";
  const zoomOut = document.createElement("button");
  zoomOut.type = "button";
  zoomOut.textContent = "－";
  zoomOut.title = "缩小";
  const reset = document.createElement("button");
  reset.type = "button";
  reset.textContent = "复位";
  const exportBtn = document.createElement("button");
  exportBtn.type = "button";
  exportBtn.textContent = "导出 SVG";
  head.append(filterSelect, search, zoomIn, zoomOut, reset, exportBtn);
  card.append(head);

  const viewport = document.createElement("div");
  viewport.className = "relation-graph-viewport";
  const svg = svgEl("svg", { class: "relation-graph-svg", viewBox: "0 0 980 400" });
  viewport.append(svg);
  card.append(viewport);
  const legend = document.createElement("div");
  legend.className = "relation-graph-legend hint";
  for (const [rel, label] of Object.entries(REL_LABELS)) {
    const tag = document.createElement("span");
    tag.className = `graph-rel-tag rel-${rel}`;
    tag.textContent = `${label} (${rel})`;
    legend.append(tag);
  }
  card.append(legend);

  let currentGraph = { nodes: [], edges: [], stats: {} };
  let zoom = 1;
  let panX = 0;
  let panY = 0;
  let dragging = false;
  let dragStart = { x: 0, y: 0, panX: 0, panY: 0 };

  function applyTransform() {
    const group = svg.querySelector("g.graph-root");
    if (group) {
      group.setAttribute("transform", `translate(${panX} ${panY}) scale(${zoom})`);
    }
  }

  function openDetail(node) {
    const backdrop = document.createElement("div");
    backdrop.className = "modal-backdrop";
    const modal = document.createElement("div");
    modal.className = "modal";
    const modalHead = document.createElement("div");
    modalHead.className = "modal-head";
    const title = document.createElement("h3");
    title.textContent = node.label;
    const close = document.createElement("button");
    close.type = "button";
    close.textContent = "关闭";
    modalHead.append(title, close);
    modal.append(modalHead);
    const meta = document.createElement("div");
    meta.className = "hint";
    meta.textContent = `类型：${node.type} · 分类：${node.kind ?? "-"}${node.session_id ? ` · 会话：${node.session_id}` : ""}`;
    modal.append(meta);
    for (const [key, value] of Object.entries(node.detail ?? {})) {
      if (value === "" || value == null) continue;
      const row = document.createElement("div");
      row.className = "rule-row";
      const label = document.createElement("strong");
      label.textContent = `${key}：`;
      const body = document.createElement("span");
      body.className = "rule-detail";
      body.textContent = String(value);
      row.append(label, body);
      modal.append(row);
    }
    const links = document.createElement("div");
    links.className = "composer-actions";
    for (const evidenceId of node.evidence_ids ?? []) {
      const link = document.createElement("a");
      link.className = "evidence-chip";
      link.textContent = `查看证据 ${evidenceId}`;
      link.href = `/api/evidence/${encodeURIComponent(evidenceId)}/raw`;
      link.target = "_blank";
      link.rel = "noopener";
      links.append(link);
    }
    for (const [label, href] of node.links ?? []) {
      const link = document.createElement("a");
      link.textContent = label;
      link.href = href;
      links.append(link);
    }
    modal.append(links);
    backdrop.append(modal);
    document.body.append(backdrop);
    close.addEventListener("click", () => backdrop.remove());
    backdrop.addEventListener("click", (event) => {
      if (event.target === backdrop) backdrop.remove();
    });
  }

  function render(graph) {
    currentGraph = graph ?? { nodes: [], edges: [], stats: {} };
    head.querySelector("strong").textContent = "资产—事实—节点/证据关系图";
    const stats = currentGraph.stats ?? {};
    statLine.textContent = `资产 ${stats.assets ?? 0} · 事实 ${stats.facts ?? 0} · 节点 ${stats.nodes ?? 0} · 证据 ${stats.evidence ?? 0}`;
    svg.textContent = "";
    const nodes = currentGraph.nodes ?? [];
    const edges = currentGraph.edges ?? [];
    if (nodes.length === 0) {
      const hint = document.createElement("div");
      hint.className = "hint";
      hint.textContent = "暂无关系数据：先绑定资产组并运行一次任务，或登记资产事实。";
      svg.append(hint);
      return;
    }
    const filter = filterSelect.value;
    const query = search.value.trim().toLowerCase();
    const visible = new Set();
    for (const node of nodes) {
      const matchFilter =
        filter === "all" ||
        (filter === "finding" && node.kind === "finding") ||
        (filter === "negative" && node.kind === "negative") ||
        (filter === "uncovered" && node.type === "asset" && node.kind === "uncovered");
      const matchQuery = !query || node.label.toLowerCase().includes(query) || String(node.detail?.全文 ?? "").toLowerCase().includes(query);
      if (matchFilter && matchQuery) visible.add(node.id);
    }
    const columns = [
      nodes.filter((n) => n.type === "asset"),
      nodes.filter((n) => n.type === "fact"),
      nodes.filter((n) => n.type === "node" || n.type === "evidence"),
    ];
    const colX = [20, 360, 700];
    const width = 250;
    const rowH = 48;
    const maxRows = Math.max(1, ...columns.map((col) => col.length));
    const height = Math.max(320, maxRows * rowH + 60);
    svg.setAttribute("viewBox", `0 0 980 ${height}`);
    const root = svgEl("g", { class: "graph-root" });
    svg.append(root);

    const positions = new Map();
    columns.forEach((col, colIndex) => {
      col.forEach((node, rowIndex) => {
        positions.set(node.id, {
          x: colX[colIndex],
          y: 30 + rowIndex * rowH,
          w: width,
          h: 36,
          node,
        });
      });
    });
    const edgeLayer = svgEl("g", { class: "graph-edges" });
    const nodeLayer = svgEl("g", { class: "graph-nodes" });
    root.append(edgeLayer, nodeLayer);

    for (const edge of edges) {
      const from = positions.get(edge.src);
      const to = positions.get(edge.dst);
      if (!from || !to) continue;
      const active = visible.has(edge.src) && visible.has(edge.dst);
      const x1 = from.x + from.w;
      const y1 = from.y + from.h / 2;
      const x2 = to.x;
      const y2 = to.y + to.h / 2;
      const cx = (x1 + x2) / 2;
      const path = svgEl("path", {
        class: `graph-edge rel-${edge.rel}${active ? "" : " muted"}`,
        d: `M ${x1} ${y1} C ${cx} ${y1}, ${cx} ${y2}, ${x2} ${y2}`,
      });
      edgeLayer.append(path);
      if (active && from.x < to.x) {
        const label = svgEl("text", {
          class: `graph-edge-label rel-${edge.rel}`,
          x: cx,
          y: (y1 + y2) / 2 - 4,
          "text-anchor": "middle",
        });
        label.textContent = edge.label || edge.rel;
        edgeLayer.append(label);
      }
    }
    for (const pos of positions.values()) {
      const active = visible.has(pos.node.id);
      const group = svgEl("g", {
        class: `graph-node type-${pos.node.type} kind-${pos.node.kind ?? "default"}${active ? "" : " muted"}`,
        transform: `translate(${pos.x} ${pos.y})`,
      });
      group.append(svgEl("rect", { width: pos.w, height: pos.h, rx: 12, ry: 12 }));
      const text = svgEl("text", { x: 12, y: 23, "font-size": 12 });
      text.textContent = pos.node.label;
      group.append(text);
      group.addEventListener("click", () => openDetail(pos.node));
      nodeLayer.append(group);
    }
    applyTransform();
  }

  zoomIn.addEventListener("click", () => {
    zoom = Math.min(2.5, zoom + 0.15);
    applyTransform();
  });
  zoomOut.addEventListener("click", () => {
    zoom = Math.max(0.4, zoom - 0.15);
    applyTransform();
  });
  reset.addEventListener("click", () => {
    zoom = 1;
    panX = 0;
    panY = 0;
    applyTransform();
  });
  filterSelect.addEventListener("change", () => render(currentGraph));
  search.addEventListener("input", () => render(currentGraph));
  viewport.addEventListener(
    "wheel",
    (event) => {
      if (!event.ctrlKey && !event.metaKey) return;
      event.preventDefault();
      zoom = Math.max(0.4, Math.min(2.5, zoom + (event.deltaY < 0 ? 0.1 : -0.1)));
      applyTransform();
    },
    { passive: false },
  );
  viewport.addEventListener("pointerdown", (event) => {
    if (event.target.closest(".graph-node")) return;
    dragging = true;
    dragStart = { x: event.clientX, y: event.clientY, panX, panY };
    viewport.setPointerCapture(event.pointerId);
  });
  viewport.addEventListener("pointermove", (event) => {
    if (!dragging) return;
    panX = dragStart.panX + event.clientX - dragStart.x;
    panY = dragStart.panY + event.clientY - dragStart.y;
    applyTransform();
  });
  viewport.addEventListener("pointerup", () => {
    dragging = false;
  });
  exportBtn.addEventListener("click", () => {
    const clone = svg.cloneNode(true);
    clone.setAttribute("xmlns", SVG_NS);
    const style = document.createElementNS(SVG_NS, "style");
    style.textContent = `
      .graph-node rect { fill: var(--panel-2, #1a1d29); stroke: var(--border-2, #2f3448); }
      .graph-node text { fill: var(--text, #151821); font-family: sans-serif; }
      .graph-edge { fill: none; stroke: var(--muted, #8d94a8); stroke-width: 1.4; }
      .graph-edge-label { fill: var(--muted, #8d94a8); font-size: 10px; }
    `;
    clone.prepend(style);
    const blob = new Blob([new XMLSerializer().serializeToString(clone)], { type: "image/svg+xml;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = "wind-chalk-relation-graph.svg";
    link.click();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  });

  return { element: card, render };
}
