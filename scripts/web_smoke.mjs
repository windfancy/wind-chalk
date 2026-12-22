// 前端“能启动 + 按钮不炸”的无浏览器冒烟（Node + 极简假 DOM + fetch 桩）。
//
// 目的：抓住「模块 import 路径错 / 启动期或点击时 ReferenceError/TDZ」这类单靠 node --check
// 看不出来的问题（main.js 曾把 ../api.js 写成 404，导致整页按钮全空点）。
// 用法：node scripts/web_smoke.mjs  （由 verify.ps1 调用）

import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import path from "node:path";

const root = path.resolve(process.cwd(), "web", "js");

class ClassList {
  constructor(el) {
    this.el = el;
    this.set = new Set();
  }
  add(...names) {
    for (const name of names) this.set.add(name);
  }
  remove(...names) {
    for (const name of names) this.set.delete(name);
  }
  toggle(name, force) {
    if (force === undefined) {
      if (this.set.has(name)) this.set.delete(name);
      else this.set.add(name);
    } else if (force) {
      this.set.add(name);
    } else {
      this.set.delete(name);
    }
  }
  contains(name) {
    return this.set.has(name);
  }
}

class Element {
  constructor(tag) {
    this.tagName = String(tag || "div").toUpperCase();
    this.children = [];
    this.parent = null;
    this.listeners = new Map();
    this.attributes = new Map();
    this.style = {};
    this.classList = new ClassList(this);
    this._text = "";
    this._className = "";
    this.id = "";
    this.hidden = false;
    this.disabled = false;
    this.value = "";
    this.type = "";
    this.checked = false;
    this.files = [];
    this.dataset = {};
    this.href = "";
    this.title = "";
    this.placeholder = "";
    this.rows = 0;
    this.rel = "";
    this.target = "";
  }
  get className() {
    return this._className;
  }
  set className(value) {
    this._className = String(value || "");
    this.classList = new ClassList(this);
    for (const name of this._className.split(/\s+/).filter(Boolean)) {
      this.classList.add(name);
    }
  }
  get textContent() {
    if (this.children.length === 0) return this._text;
    return this.children.map((child) => child.textContent ?? "").join("");
  }
  set textContent(value) {
    this.children = [];
    this._text = String(value ?? "");
  }
  set innerHTML(value) {
    this.children = [];
    this._text = String(value ?? "");
  }
  append(...nodes) {
    for (const node of nodes) {
      if (node === null || node === undefined) continue;
      if (typeof node === "string") {
        const text = new Element("#text");
        text._text = node;
        this.children.push(text);
        continue;
      }
      if (node.isFragment) {
        for (const child of node.children) {
          this.children.push(child);
          child.parent = this;
        }
        continue;
      }
      this.children.push(node);
      node.parent = this;
    }
  }
  appendChild(node) {
    this.append(node);
    return node;
  }
  remove() {
    if (this.parent) {
      this.parent.children = this.parent.children.filter((child) => child !== this);
    }
  }
  addEventListener(type, handler) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(handler);
  }
  removeEventListener(type, handler) {
    const list = this.listeners.get(type) || [];
    this.listeners.set(
      type,
      list.filter((item) => item !== handler),
    );
  }
  dispatchEvent(event) {
    const list = this.listeners.get(event?.type) || [];
    for (const handler of list) handler(event);
    return true;
  }
  click() {
    if (this.disabled) return;
    this.dispatchEvent({ type: "click", preventDefault() {}, stopPropagation() {}, key: "" });
    // 浏览器默认行为：表单内的提交按钮会触发 form 的 submit 事件
    if (this.tagName === "BUTTON" && (this.type === "submit" || this.type === "")) {
      const form = findForm(this);
      if (form) {
        form.dispatchEvent({ type: "submit", preventDefault() {}, stopPropagation() {} });
      }
    }
  }
  focus() {}
  removeAttribute(name) {
    this.attributes.delete(name);
  }
  scrollIntoView() {}
  setAttribute(name, value) {
    this.attributes.set(name, String(value));
  }
  getAttribute(name) {
    return this.attributes.get(name) ?? null;
  }
  querySelector() {
    return null;
  }
  querySelectorAll() {
    return [];
  }
}

class Fragment {
  constructor() {
    this.isFragment = true;
    this.children = [];
  }
  append(...nodes) {
    for (const node of nodes) {
      if (node === null || node === undefined) continue;
      if (typeof node === "string") {
        const text = new Element("#text");
        text._text = node;
        this.children.push(text);
      } else if (node.isFragment) {
        this.children.push(...node.children);
      } else {
        this.children.push(node);
      }
    }
  }
  appendChild(node) {
    this.append(node);
    return node;
  }
}

const appRoot = new Element("div");
appRoot.id = "app";
const versionNode = new Element("span");
versionNode.id = "version";
const connNode = new Element("span");
connNode.id = "conn";
const topbar = new Element("header");
topbar.className = "topbar";
const knownIds = { app: appRoot, version: versionNode, conn: connNode };

const windowListeners = new Map();
globalThis.window = {
  location: { hash: "#/" },
  addEventListener(type, handler) {
    if (!windowListeners.has(type)) windowListeners.set(type, []);
    windowListeners.get(type).push(handler);
  },
  dispatchEvent(event) {
    const list = windowListeners.get(event?.type) || [];
    for (const handler of list) handler(event);
    return true;
  },
  prompt: () => null,
  reload() {},
  confirm: () => true,
};
globalThis.HashChangeEvent = class HashChangeEvent {
  constructor(type) {
    this.type = type;
  }
};
globalThis.Event = class Event {
  constructor(type) {
    this.type = type;
  }
};
const documentListeners = new Map();
globalThis.document = {
  getElementById(id) {
    return knownIds[id] ?? null;
  },
  querySelector(selector) {
    if (selector === ".topbar") return topbar;
    return null;
  },
  querySelectorAll() {
    return [];
  },
  createElement(tag) {
    return new Element(tag);
  },
  createDocumentFragment() {
    return new Fragment();
  },
  createTextNode(text) {
    const node = new Element("#text");
    node._text = String(text ?? "");
    return node;
  },
  documentElement: {
    dataset: {},
    style: { setProperty() {} },
  },
  addEventListener(type, handler) {
    if (!documentListeners.has(type)) documentListeners.set(type, []);
    documentListeners.get(type).push(handler);
  },
  body: new Element("body"),
};
globalThis.location = window.location;
window.confirm = () => true;
window.prompt = () => null;
globalThis.localStorage = {
  store: new Map(),
  getItem(key) {
    return this.store.get(key) ?? null;
  },
  setItem(key, value) {
    this.store.set(key, String(value));
  },
  removeItem(key) {
    this.store.delete(key);
  },
};

// ---------------- fetch 桩：按路径返回最小可用形状 ----------------
const fixtures = {
  "/api/auth/me": {
    user: { name: "local", role: "admin" },
    authenticated: true,
    auth: "auto",
    auth_required: false,
    needs_setup: false,
    csrfToken: "x".repeat(32),
    loopback: true,
  },
  "/api/version": { name: "wind-chalk", version: "0.0.1", schema_version: 3 },
  "/api/health": {
    status: "degraded",
    db: { ok: true, schema_version: 10 },
    key: { present: true },
    server: { loopback: true, auth_mode: "auto" },
    paths: { home: "/home/u/.wind-chalk", db_file: "/home/u/.wind-chalk/data/wind-chalk.db" },
    config_issues: [{ level: "warning", key: "roles.judge", message: "未绑定 judge 角色" }],
  },
  "/api/sessions": {
    sessions: [
      {
        id: "s_1",
        title: "测试会话",
        cwd: null,
        status: "active",
        running: false,
        cwd_trusted: false,
        has_project_config: false,
        spent_tokens: 10,
        budget_tokens: 0,
      },
    ],
  },
  "/api/sessions/s_1": {
    session: {
      id: "s_1",
      title: "测试会话",
      cwd: null,
      running: false,
      cwd_trusted: false,
      has_project_config: false,
      spent_tokens: 10,
      budget_tokens: 0,
    },
  },
  "/api/sessions/s_1/messages": { messages: [] },
  "/api/sessions/s_1/channel": { messages: [] },
  "/api/sessions/s_1/evidence": { evidence: [] },
  "/api/sessions/s_1/plan": { plan: null, evaluations: [], compactions: [] },
  "/api/sessions/s_1/compactions": { compactions: [] },
  "/api/sessions/s_1/attachments": { attachments: [] },
  "/api/sessions/s_1/roles": { overrides: [] },
  "/api/settings": {
    items: [
      { key: "tools.allow_risk", kind: "enum", value: "medium", default: "medium", values: ["low", "medium", "high"], description: "工具风险上限", source: "default" },
      { key: "tools.approval_rules", kind: "str", value: "[]", default: "[]", description: "审批规则", source: "default" },
      { key: "tools.deny_rules", kind: "str", value: "[{\"id\":\"deny-rm-root\",\"rule\":{\"kind\":\"regex\",\"pattern\":\"rm -rf /\"}}]", default: "[]", description: "硬拒规则", source: "default" },
      { key: "tools.target_scope", kind: "str", value: "[\"example.com\"]", default: "[]", description: "目标范围限制", source: "db" },
      { key: "tools.target_scope_mode", kind: "enum", value: "approval", default: "approval", values: ["approval", "deny"], description: "目标范围外策略", source: "default" },
      { key: "workspace.default_cwd", kind: "str", value: "", default: "", description: "默认工作空间目录", source: "default" },
      { key: "memory.recall_half_life_days", kind: "int", value: 30, default: 30, min: 1, max: 365, description: "召回半衰期（天）", source: "default" },
      { key: "executor.local_min_context_window", kind: "int", value: 32000, default: 32000, min: 1024, max: 2000000, description: "本地最小窗口", source: "default" },
      { key: "context.compaction.percent", kind: "int", value: 80, default: 80, min: 10, max: 95, description: "压缩阈值", source: "default" },
    ],
    groups: [],
  },
  "/api/settings/export": {
    version: 1,
    exported_at: "2026-01-01T00:00:00Z",
    settings: { "tools.allow_risk": "low" },
  },
  "/api/settings/import": { items: [], imported: { mode: "merge", applied: 1 } },
  "/api/settings/reset": { items: [] },
  "/api/settings/presets": {
    presets: [
      { id: "default", name: "恢复默认", description: "白名单设置项恢复内置默认值", settings: { "tools.allow_risk": "medium" } },
      { id: "strict_security", name: "严格安全", description: "更保守的安全参数", settings: { "tools.allow_risk": "low" } },
    ],
    keys: ["tools.allow_risk"],
  },
  "/api/settings/presets/default/apply": {
    preset: "default",
    dry_run: true,
    changes: [{ key: "tools.allow_risk", from: "low", to: "medium" }],
    applied: false,
  },
  "/api/settings/presets/strict_security/apply": {
    preset: "strict_security",
    dry_run: true,
    changes: [{ key: "tools.allow_risk", from: "medium", to: "low" }],
    applied: false,
  },
  "/api/model-profiles": { profiles: [] },
  "/api/roles": { bindings: [], chains: {} },
  "/api/usage": { totals: {}, rows: [] },
  "/api/notify/channels": {
    channels: [
      { id: "ntf_1", name: "演示群", kind: "webhook", url: "https://example.com/hook", has_secret: false, events: [], enabled: true, created_at: "2026-01-01T00:00:00Z", updated_at: "2026-01-01T00:00:00Z" },
    ],
    events: ["run.completed", "run.failed", "run.cancelled", "subagent.finished", "approval.pending", "question.pending"],
  },
  "/api/notify/channels/ntf_1": { id: "ntf_1", name: "演示群", kind: "webhook", url: "https://example.com/hook", has_secret: false, events: [], enabled: true, created_at: "2026-01-01T00:00:00Z", updated_at: "2026-01-01T00:00:00Z" },
  "/api/notify/channels/ntf_1/test": { ok: true, status_code: 200, error: null },
  "/api/notify/deliveries": { deliveries: [] },
  "/api/custom-tools": { tools: [], warnings: [] },
  "/api/llm-records": { records: [] },
  "/api/llm-records/1": {
    id: 1,
    session_id: "s_1",
    run_id: "r_1",
    subagent_id: null,
    role: "executor",
    profile: "local-mock",
    model: "mock-model",
    request: { model: "mock-model", messages: [], tools: [] },
    response_text: "演示回复",
    tool_calls: [],
    input_tokens: 10,
    output_tokens: 5,
    duration_ms: 12,
    status: "ok",
    error: null,
    created_at: "2026-01-01T00:00:00Z",
  },
  "/api/memory": {
    entries: [
      { id: "mem_1", scope: "long_term", kind: "fact", status: "candidate", text: "演示候选事实" },
    ],
  },
  "/api/memory/graph": {
    nodes: [{ name: "wind-chalk", aliases: ["wc"] }],
    edges: [{ subject: "wind-chalk", predicate: "uses", object: "sqlite", text: "wind-chalk uses sqlite" }],
  },
  "/api/memory/recalls": {
    recalls: [
      { id: "rc_1", session_id: "s_1", run_id: "r_1", query: "演示查询", injected_ids: ["mem_1"], candidates_count: 2, injected_count: 1, block_tokens: 12, created_at: "2026-01-01T00:00:00Z" },
    ],
  },
  "/api/memory/bulk": { action: "accept", applied: 1, failed: 0, results: [] },
  "/api/approvals": { approvals: [] },
  "/api/questions": { questions: [] },
  "/api/skills": { resources: [] },
  "/api/prompt-templates": { resources: [] },
  "/api/tools": {
    builtin: [
      { name: "read", description: "读文件", risk: "low", effective_risk: "low", approval: "inherit", policy_risk: null, enabled: true },
    ],
    cli_tools: [],
    custom_tools: [],
    disabled: [],
    policies: {},
    allow_risk: "medium",
  },
  "/api/fs/list": { path: "/tmp", parent: null, entries: [] },
  "/api/cli-tools/probe": { name: "demo", command: "demo", args: [], description: "演示", params: { type: "object", properties: {} }, risk: "medium", flags: [], help_preview: "Usage: demo" },
  "/api/cli-tools": { tools: [], warnings: [] },
  "/api/mcp-servers": { servers: [], warnings: [], probed: false },
  "/api/trust": { trusted: [] },
  "/api/approvals/history": { decisions: [] },
  "/api/findings/find_1/verification": {
    finding: { id: "find_1", kind: "risk", content: "发现并发登录竞态", verification_status: "verified", poe_level: "exploit", verification_note: "已复现", evidence_ids: ["ev_1"] },
    verification: { id: "fv_1", action: "verify", to_status: "verified", poe_level: "exploit" },
  },
  "/api/findings/find_1/retest": {
    finding: { id: "find_1", kind: "risk", content: "发现并发登录竞态", verification_status: "needs_retest", poe_level: "poc", retest_count: 1, retest_task_id: "task_retest" },
    task: { id: "task_retest", title: "重测：发现并发登录竞态", status: "pending" },
  },
  "/api/findings/find_1/verifications": { finding_id: "find_1", verifications: [] },
  "/api/sessions/s_1/scope": { session_id: "s_1", targets: null, inherited: true, global_targets: [], effective_targets: [], mode: "approval" },
  "/api/sessions/s_1/subagents": { subagent: { id: "sub_2", name: "新子代理", status: "queued" } },
  "/api/subagents/sub_1": {
    subagent: { id: "sub_1", name: "并行任务一", role: "executor", status: "running", depth: 1, task_id: "task_1", child_session_id: "s_child", created_at: "2026-01-01T00:00:00Z" },
    findings: [],
    messages: [{ role: "user", content: { text: "任务指令" }, created_at: "2026-01-01T00:00:00Z" }],
  },
  "/api/subagents/sub_1/steer": { queued: true },
  "/api/subagents/sub_1/cancel": { ok: true },
  "/api/sessions/s_1/subagents/traces": { matches: [] },
  "/api/sessions/s_1/board": {
    session: { id: "s_1", title: "演示会话", cwd: "/tmp", status: "active" },
    run: { id: "r_1", status: "running", goal: "演示目标" },
    tasks: [
      { id: "task_1", title: "实现登录接口", status: "pending", owner: "executor", plan_node_key: "T1", acceptance: "cargo test 通过", description: "", result_summary: null, review_note: null, priority: 0, position: 0 },
    ],
    findings: [
      { id: "find_1", kind: "risk", content: "发现并发登录竞态", source: "executor", task_id: null, created_at: "2026-01-01T00:00:00Z", verification_status: "unverified", poe_level: "poc", verification_note: null, evidence_ids: [], verified_by: null, verified_at: null, retest_count: 0, retest_task_id: null, last_retested_at: null },
    ],
    subagents: [
      { id: "sub_1", name: "并行任务一", role: "executor", status: "running", depth: 1, task_id: "task_1", child_session_id: "s_child", result_summary: null, error: null, created_at: "2026-01-01T00:00:00Z", started_at: "2026-01-01T00:00:01Z", ended_at: null },
    ],
    agents: [
      { role: "planner", chain: ["local-mock"], bound: true, status: "active", tasks: { assigned: 0, in_progress: 0, review: 0, done: 0, failed: 0 }, current_task: null, missing: [], tools: ["read"] },
      { role: "executor", chain: ["local-mock"], bound: true, status: "active", tasks: { assigned: 1, in_progress: 0, review: 0, done: 0, failed: 0 }, current_task: null, missing: [], tools: ["read"] },
    ],
    tools: [
      { name: "read", description: "读文件", source: "builtin", risk: "low" },
      { name: "bash", description: "运行命令", source: "builtin", risk: "medium" },
    ],
    stats: { pending: 1, total: 1 },
  },
  "/api/fs/pick": { path: null, cancelled: true },
  "/api/db/migrate": {
    path: "/data/new.db",
    bytes: 4096,
    config_updated: true,
    config_file: "/home/u/.wind-chalk/config.json",
    restart_required: true,
  },
  "/api/logs": { lines: [], path: "", total_lines: 0 },
  "/api/catalog/models": { models: [] },
  "/api/channel/search": { messages: [] },
  "/api/runs/r_1/replay": { run: { status: "completed" }, channel: [], tool_calls: [], evidence_ids: [], evaluations: [] },
};
const calls = [];
globalThis.fetch = async (url, options = {}) => {
  const pathOnly = String(url).split("?")[0];
  let parsedBody = null;
  if (typeof options.body === "string" && options.body) {
    try {
      parsedBody = JSON.parse(options.body);
    } catch {
      parsedBody = options.body;
    }
  }
  calls.push({ method: (options.method || "GET").toUpperCase(), path: pathOnly, body: parsedBody });
  const payload = fixtures[pathOnly] ?? {};
  return {
    ok: true,
    status: 200,
    async text() {
      return JSON.stringify(payload);
    },
    async json() {
      return payload;
    },
  };
};

const errors = [];
process.on("unhandledRejection", (reason) => {
  errors.push(`unhandledRejection: ${reason?.stack || reason}`);
});
process.on("uncaughtException", (error) => {
  errors.push(`uncaughtException: ${error?.stack || error}`);
});

function collectButtons(node, out = []) {
  if (!node) return out;
  if (node.listeners && (node.listeners.get("click") || []).length > 0) out.push(node);
  for (const child of node.children || []) collectButtons(child, out);
  return out;
}

function findAll(node, predicate, out = []) {
  if (!node) return out;
  if (predicate(node)) out.push(node);
  for (const child of node.children || []) findAll(child, predicate, out);
  return out;
}

function findForm(node) {
  let current = node;
  while (current) {
    if (current.tagName === "FORM") return current;
    current = current.parent;
  }
  return null;
}

const tick = () => new Promise((resolve) => setTimeout(resolve, 15));

async function main() {
  await import(pathToFileURL(path.join(root, "main.js")).href);
  await tick();
  if (errors.length > 0) throw new Error(errors.join("\n"));

  const routes = [
    "",
    "#/chat/s_1",
    "#/models",
    "#/roles",
    "#/tools",
    "#/security",
    "#/resources",
    "#/managers",
    "#/appearance",
    "#/tasks",
    "#/tasks/s_1",
    "#/usage",
    "#/llm-records",
    "#/notify",
    "#/memory",
    "#/diagnostics",
    "#/channel",
    "#/channel/s_1",
    "#/replay",
    "#/replay/r_1",
    "#/plan/s_1",
    "#/review",
    "#/settings",
  ];
  for (const hash of routes) {
    window.location.hash = hash || "#/";
    window.dispatchEvent(new HashChangeEvent("hashchange"));
    await tick();
    const buttons = collectButtons(appRoot);
    for (const button of buttons) {
      button.click();
    }
    await tick();
    if (errors.length > 0) {
      throw new Error(`路由 ${hash || "#/"} 出错:\n${errors.join("\n")}`);
    }
  }

  // 回归：模型页保存必须真的触发 POST /api/model-profiles（提交按钮必须在 <form> 内）
  window.location.hash = "#/models";
  window.dispatchEvent(new HashChangeEvent("hashchange"));
  await tick();
  const forms = [];
  const walk = (node) => {
    if (!node) return;
    if (node.tagName === "FORM") forms.push(node);
    for (const child of node.children || []) walk(child);
  };
  walk(appRoot);
  const modelForm = forms[0];
  if (!modelForm) throw new Error("模型页没有找到 <form>");
  const inputs = [];
  const walkInputs = (node) => {
    if (!node) return;
    if (node.tagName === "INPUT" || node.tagName === "SELECT" || node.tagName === "TEXTAREA") inputs.push(node);
    for (const child of node.children || []) walkInputs(child);
  };
  walkInputs(modelForm);
  const byPlaceholder = (part) => inputs.find((node) => String(node.placeholder || "").includes(part));
  byPlaceholder("local-qwen").value = "smoke-model";
  byPlaceholder("8080").value = "https://api.example.com/v1";
  byPlaceholder("qwen3-coder").value = "smoke-1";
  // 缺必填（name 为空）提交：不发请求且有错误提示
  byPlaceholder("local-qwen").value = "";
  calls.length = 0;
  modelForm.dispatchEvent({ type: "submit", preventDefault() {}, stopPropagation() {} });
  await tick();
  if (calls.some((call) => call.path === "/api/model-profiles" && call.method === "POST")) {
    throw new Error("模型页缺必填时不应发出保存请求");
  }
  const notice = appRoot.textContent.includes("请补全必填项");
  if (!notice) throw new Error("模型页缺必填时没有显示校验提示");
  // 填齐必填 + 选择思考链强度后提交 → 必须发出 POST
  byPlaceholder("local-qwen").value = "smoke-model";
  const thinkingSelect = inputs.find(
    (node) =>
      node.tagName === "SELECT" &&
      (node.children || []).some((option) => option.value === "medium") &&
      (node.children || []).some((option) => option.value === "high"),
  );
  if (thinkingSelect) thinkingSelect.value = "high";
  calls.length = 0;
  modelForm.dispatchEvent({ type: "submit", preventDefault() {}, stopPropagation() {} });
  await tick();
  const saved = calls.find((call) => call.path === "/api/model-profiles" && call.method === "POST");
  if (!saved) throw new Error("模型页点击保存没有发出 POST /api/model-profiles（提交按钮不在 form 内？）");
  if (saved.body?.name !== "smoke-model" || saved.body?.thinking !== "high") {
    throw new Error(`模型保存请求体不对: ${JSON.stringify(saved.body)}`);
  }

  // 回归：导航链接与路由表一致（index.html 的每一条 nav-* 都指向 ROUTES 的对应路由，反之亦然）
  const { ROUTES, parseHash } = await import(pathToFileURL(path.join(root, "routes.js")).href);
  const html = readFileSync(path.join(root, "..", "index.html"), "utf8");
  const anchors = [...html.matchAll(/<a[^>]*href="#(\/[^"]*)"[^>]*id="nav-([^"]+)"/g)].map((match) => ({
    hash: match[1],
    nav: match[2],
  }));
  if (anchors.length === 0) throw new Error("index.html 没有解析到任何导航链接");
  for (const anchor of anchors) {
    const parsed = parseHash(`#${anchor.hash}`);
    const route = ROUTES.find((item) => item.name === parsed.name);
    if (!route) throw new Error(`导航 ${anchor.nav} 的 hash ${anchor.hash} 没有对应路由`);
    if (route.nav !== anchor.nav) {
      throw new Error(`导航 ${anchor.nav} 指向 ${anchor.hash}，但该路由高亮的是 ${route.nav}`);
    }
  }
  const navIds = new Set(anchors.map((anchor) => anchor.nav));
  for (const nav of new Set(ROUTES.map((route) => route.nav))) {
    if (!navIds.has(nav)) throw new Error(`路由导航 ${nav} 在 index.html 里没有对应链接`);
  }

  // 回归：数据通道页不带 sessionId 也能选会话并自动加载第一条会话
  window.location.hash = "#/channel";
  window.dispatchEvent(new HashChangeEvent("hashchange"));
  await tick();
  await tick();
  if (!appRoot.textContent.includes("通道消息 · s_1")) {
    throw new Error("数据通道页（#/channel）没有自动选中会话并加载");
  }

  // 回归：运行回放页不带 runId 时显示运行选择器（#/replay 导航入口可用）
  window.location.hash = "#/replay";
  window.dispatchEvent(new HashChangeEvent("hashchange"));
  await tick();
  if (!appRoot.textContent.includes("选择要回放的运行")) {
    throw new Error("运行回放页（#/replay）缺少运行选择器");
  }

  // 回归：任务白板拆模块后数据共享（只读看板）仍渲染，且任务是只读区分明确
  window.location.hash = "#/tasks/s_1";
  window.dispatchEvent(new HashChangeEvent("hashchange"));
  await tick();
  if (!appRoot.textContent.includes("数据共享（只读看板）")) {
    throw new Error("任务白板缺少「数据共享（只读看板）」区块");
  }
  if (!appRoot.textContent.includes("子代理（独立子会话并行执行）")) {
    throw new Error("任务白板缺少子代理面板（拆模块后未挂载？）");
  }

  // 回归：诊断页健康卡片展示 config_issues（0.2.0 配置体检）
  window.location.hash = "#/diagnostics";
  window.dispatchEvent(new HashChangeEvent("hashchange"));
  await tick();
  if (!appRoot.textContent.includes("roles.judge")) {
    throw new Error("诊断页没有展示 /api/health 的 config_issues");
  }

  // 回归：设置页预设列表 + 预览差异（dry_run 请求 + 变更列表渲染）
  window.location.hash = "#/settings";
  window.dispatchEvent(new HashChangeEvent("hashchange"));
  await tick();
  if (!appRoot.textContent.includes("严格安全")) {
    throw new Error("设置页没有加载预设列表（GET /api/settings/presets）");
  }
  const previewButton = findAll(
    appRoot,
    (node) => node.tagName === "BUTTON" && node.textContent === "预览差异",
  )[0];
  const presetSelect = findAll(
    appRoot,
    (node) =>
      node.tagName === "SELECT" &&
      (node.children || []).some((option) => option.value === "strict_security"),
  )[0];
  if (!previewButton || !presetSelect) {
    throw new Error("设置页缺少预设预览控件");
  }
  presetSelect.value = "strict_security";
  calls.length = 0;
  previewButton.click();
  await tick();
  const previewCall = calls.find(
    (call) => call.path === "/api/settings/presets/strict_security/apply" && call.method === "POST",
  );
  if (!previewCall || previewCall.body?.dry_run !== true) {
    throw new Error("设置页点击预览差异没有发出 dry_run 请求");
  }
  if (!appRoot.textContent.includes("tools.allow_risk")) {
    throw new Error("设置页预览差异没有渲染变更列表");
  }

  // 回归：记忆页批量接受候选（勾选 → POST /api/memory/bulk）
  window.location.hash = "#/memory";
  window.dispatchEvent(new HashChangeEvent("hashchange"));
  await tick();
  if (!appRoot.textContent.includes("最近召回")) {
    throw new Error("记忆页缺少最近召回卡片");
  }
  const pick = findAll(
    appRoot,
    (node) => node.tagName === "INPUT" && node.type === "checkbox" && String(node.title || "").includes("批量"),
  )[0];
  const bulkAccept = findAll(
    appRoot,
    (node) => node.tagName === "BUTTON" && node.textContent === "批量接受",
  )[0];
  if (!pick || !bulkAccept) {
    throw new Error("记忆页缺少候选批量操作控件");
  }
  pick.checked = true;
  pick.dispatchEvent({ type: "change" });
  calls.length = 0;
  bulkAccept.click();
  await tick();
  const bulkCall = calls.find((call) => call.path === "/api/memory/bulk" && call.method === "POST");
  if (!bulkCall || bulkCall.body?.action !== "accept" || !(bulkCall.body?.ids ?? []).includes("mem_1")) {
    throw new Error("记忆页批量接受没有发出 POST /api/memory/bulk");
  }

  console.log(`web_smoke 通过：${routes.length} 个路由启动/点击无异常，模型保存、配置预设、记忆批量、诊断体检、导航一致性与通道/回放入口均已验证`);
}

main().catch((error) => {
  console.error(error?.stack || error);
  process.exit(1);
});
