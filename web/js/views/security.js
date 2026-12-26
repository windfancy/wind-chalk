/* 审批与安全页：
 * - 通用：风险上限 / 审批超时
 * - 风险与审批规则：列表式管理（审批规则 / 硬拒规则），可手动添加、删除，写入前由后端严格校验
 * - 循环检测与升级
 * - 工作空间（项目目录）信任
 */

import { api } from "../api.js";
import { renderSettingsSections } from "./settings_form.js";
import { describeError, el, pickServerPath, preparePage, showNotice } from "./ui.js";

const RULE_KINDS = [
  { value: "string", label: "包含文本（string）" },
  { value: "regex", label: "正则（regex）" },
  { value: "argv_prefix", label: "命令前缀（argv_prefix）" },
];

export function mountSecurity(root) {
  const container = preparePage(
    root,
    "审批与安全",
    "工具审批门：通用风险上限与超时；审批规则 / 硬拒规则以列表管理并可手动添加；循环检测与升级；以及工作空间（项目目录）信任。",
  );

  // 1) 通用设置
  renderSettingsSections(container, [
    {
      title: "风险与审批（通用）",
      hint: "高于风险上限的工具调用、或命中审批规则的调用会挂起等人工批准；逐工具策略在「工具」页卡片设置；硬拒规则命中直接拒绝（不进审批）。",
      prefixes: [
        "tools.allow_risk",
        "tools.approval_timeout_seconds",
        "tools.turbo",
      ],
    },
  ]);

  // 1.5) approver 模型自动审批（工具调用自动审批 + 证据/finding 建议）
  renderSettingsSections(container, [
    {
      title: "模型自动审批（approver 角色）",
      hint: "approver 需在「角色编排」显式绑定模型才生效。开启后仅风险不超过上限且置信度达标的工具调用由模型自动放行（decided_by=model）；模型拒绝/低置信/超时回落人工。硬拒规则、目标范围外、强制审批策略始终人工。证据核验与 finding 审核仅给建议并写审计。",
      prefixes: ["approvals."],
    },
  ]);

  // 2) 目标范围（结构化列表编辑器 + 命中策略）
  mountTargetScopeCard(container);

  // 3) 规则列表：审批规则 + 硬拒规则
  mountApprovalHistoryCard(container);
  mountRulesCard(container, {
    key: "tools.approval_rules",
    title: "审批规则（命中 → 挂起等人工批准）",
    hint: "列表式管理：每条规则有 id、匹配方式（包含文本 / 正则 / 命令前缀 argv）与理由。命中后审批通道会显示规则 id 与理由。",
    idPrefix: "approve",
  });
  mountRulesCard(container, {
    key: "tools.deny_rules",
    title: "硬拒规则（命中 → 直接拒绝）",
    hint: "硬拒规则优先于一切审批与逐工具策略，不进审批流程。默认包含保护性规则（如 deny-rm-root）。",
    idPrefix: "deny",
  });

  // 4) 循环检测与升级
  renderSettingsSections(container, [
    {
      title: "循环检测与升级",
      hint: "同签名同结果连续重复达到阈值时触发 loop.on_repeat；工具参数连续解析失败达到阈值时按 escalation.target 升级（默认暂停等人工，不外发）。",
      prefixes: ["loop.", "escalation."],
    },
  ]);

  mountTrustCard(container);
  return () => {};
}

/// 把一条规则条目格式化成可读文本。
function describeRule(entry) {
  const rule = entry?.rule ?? {};
  switch (rule.kind) {
    case "string":
      return `包含文本：${rule.pattern ?? ""}`;
    case "regex":
      return `正则：${rule.pattern ?? ""}`;
    case "argv_prefix":
      return `命令前缀：${(rule.argv ?? []).join(" ")}`;
    default:
      return JSON.stringify(rule);
  }
}

function mountRulesCard(container, options) {
  const card = el("section", "card");
  card.append(el("h3", null, options.title));
  card.append(el("p", "hint", options.hint));

  const list = el("div", "rule-list");
  const notice = el("div");
  card.append(list, notice);

  // 添加规则表单
  const form = el("form", "form-grid");
  const idField = el("label", "field");
  const idInput = document.createElement("input");
  idInput.type = "text";
  idInput.placeholder = `${options.idPrefix}-custom-1`;
  idField.append(el("span", null, "规则 id"), idInput);

  const kindField = el("label", "field");
  const kindSelect = document.createElement("select");
  for (const item of RULE_KINDS) {
    const option = document.createElement("option");
    option.value = item.value;
    option.textContent = item.label;
    kindSelect.append(option);
  }
  kindField.append(el("span", null, "匹配方式"), kindSelect);

  const patternField = el("label", "field wide");
  const patternInput = document.createElement("input");
  patternInput.type = "text";
  patternInput.placeholder = "要匹配的文本 / 正则表达式（argv_prefix 模式用空格分隔命令与参数）";
  patternField.append(el("span", null, "匹配内容"), patternInput);

  const reasonField = el("label", "field wide");
  const reasonInput = document.createElement("input");
  reasonInput.type = "text";
  reasonInput.placeholder = "理由（会显示在审批提示里）";
  reasonField.append(el("span", null, "理由（可选）"), reasonInput);

  const actions = el("div", "form-actions");
  const addButton = el("button", "primary", "＋ 添加规则");
  addButton.type = "submit";
  actions.append(addButton);
  form.append(idField, kindField, patternField, reasonField, actions);
  card.append(form);
  container.append(card);

  let rules = [];

  function renderRules() {
    list.textContent = "";
    if (rules.length === 0) {
      list.append(el("div", "hint", "还没有规则（可点击下方表单添加）"));
      return;
    }
    for (const entry of rules) {
      const row = el("div", "rule-row");
      const main = el("div", "rule-main");
      const head = el("div", "rule-head");
      head.append(el("strong", null, entry.id || "(无 id)"));
      head.append(el("span", "badge", entry.rule?.kind ?? "?"));
      main.append(head);
      main.append(el("div", "rule-detail", describeRule(entry)));
      if (entry.reason) {
        main.append(el("div", "hint", `理由：${entry.reason}`));
      }
      const remove = el("button", "danger", "删除");
      remove.type = "button";
      remove.addEventListener("click", () => saveRules(rules.filter((item) => item !== entry), `已删除规则 ${entry.id}`));
      row.append(main, remove);
      list.append(row);
    }
  }

  async function loadRules() {
    try {
      const payload = await api.settings();
      const spec = (payload.items ?? []).find((item) => item.key === options.key);
      const raw = spec?.value ?? "[]";
      try {
        const parsed = JSON.parse(raw);
        rules = Array.isArray(parsed) ? parsed : [];
      } catch {
        rules = [];
        showNotice(notice, "bad", `${options.key} 当前不是合法 JSON 数组，请先修复`);
      }
      renderRules();
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  }

  async function saveRules(nextRules, okText) {
    try {
      await api.putSettings({ [options.key]: JSON.stringify(nextRules) });
      rules = nextRules;
      renderRules();
      showNotice(notice, "ok", okText);
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  }

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const id = idInput.value.trim();
    const kind = kindSelect.value;
    const pattern = patternInput.value.trim();
    const reason = reasonInput.value.trim();
    if (!id) {
      showNotice(notice, "bad", "请填规则 id");
      return;
    }
    if (rules.some((entry) => entry.id === id)) {
      showNotice(notice, "bad", `规则 id 已存在：${id}`);
      return;
    }
    if (!pattern) {
      showNotice(notice, "bad", "请填匹配内容");
      return;
    }
    let rule;
    if (kind === "argv_prefix") {
      const argv = pattern.split(/\s+/).filter(Boolean);
      if (argv.length === 0) {
        showNotice(notice, "bad", "argv_prefix 至少要有一个词");
        return;
      }
      rule = { kind: "argv_prefix", argv };
    } else {
      rule = { kind, pattern };
    }
    const entry = { id, rule };
    if (reason) {
      entry.reason = reason;
    }
    await saveRules([...rules, entry], `已添加规则 ${id}`);
    if (!notice.textContent.includes("失败")) {
      idInput.value = "";
      patternInput.value = "";
      reasonInput.value = "";
    }
  });

  loadRules();
}

const SCOPE_METHODS = new Set(["get", "head", "post", "put", "patch", "delete", "options"]);

/// 给范围条目显示可读类型标签（与后端 TargetScope 解析口径一致）。
function scopeEntryKind(value) {
  let text = value.trim();
  const colon = text.indexOf(":");
  if (colon > 0 && colon < text.length - 1) {
    const head = text.slice(0, colon).toLowerCase();
    if (head.split(",").every((part) => SCOPE_METHODS.has(part))) {
      text = text.slice(colon + 1).trim();
    }
  }
  const lower = text.toLowerCase();
  if (lower === "*") return "任意";
  if (/^[a-z]+:\/\//.test(lower)) return "URL 规则";
  if (/^\d+\.\d+\.\d+\.\d+\/\d+(:\d+)?$/.test(lower)) return "CIDR";
  if (lower.startsWith("*.")) return "通配域名";
  if (/(:\d+|\/)/.test(text)) return "端口/路径";
  return "域名";
}

/// 目标范围限制（tools.target_scope）：列表式编辑器（点选/输入条目，不用手写 JSON）。
function mountTargetScopeCard(container) {
  const card = el("section", "card");
  card.append(el("h3", null, "目标范围限制（tools.target_scope）"));
  card.append(
    el(
      "p",
      "hint",
      "只对能识别出 URL / host 的参数生效。条目格式：域名（example.com）、通配（*.example.com）、IPv4 CIDR（10.0.0.0/8）、带端口/路径（example.com:8080、example.com/api/*）、URL（https://example.com:8443/api）、方法前缀（GET,POST:https://example.com/api）、*（任意）。列表为空 = 不限制。",
    ),
  );

  const list = el("div", "rule-list");
  const notice = el("div");

  // 命中范围外的处理策略
  const modeRow = el("div", "form-actions");
  const modeLabel = el("label", "field");
  const modeCaption = el("span", null, "范围外命中时");
  const modeSelect = document.createElement("select");
  for (const [value, text] of [
    ["approval", "approval：挂起等人工审批"],
    ["deny", "deny：直接拒绝"],
  ]) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = text;
    modeSelect.append(option);
  }
  modeLabel.append(modeCaption, modeSelect);
  modeRow.append(modeLabel);
  card.append(modeRow, list, notice);
  container.append(card);

  let entries = [];

  function renderEntries() {
    list.textContent = "";
    if (entries.length === 0) {
      list.append(el("div", "hint", "当前不限制目标范围（任意目标都可访问）"));
      return;
    }
    entries.forEach((value, index) => {
      const row = el("div", "rule-row");
      const kind = scopeEntryKind(value);
      const main = el("div", "rule-main");
      const head = el("div", "rule-head");
      head.append(el("strong", null, value), el("span", "badge", kind));
      main.append(head);
      const remove = el("button", "danger", "移除");
      remove.type = "button";
      remove.addEventListener("click", () => {
        entries = entries.filter((_, i) => i !== index);
        void saveEntries(`已移除条目 ${value}`);
      });
      row.append(main, remove);
      list.append(row);
    });
  }

  async function saveEntries(okText) {
    try {
      await api.putSettings({ "tools.target_scope": JSON.stringify(entries) });
      renderEntries();
      showNotice(notice, "ok", `${okText}（共 ${entries.length} 条）`);
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  }

  async function saveMode() {
    try {
      await api.putSettings({ "tools.target_scope_mode": modeSelect.value });
      showNotice(notice, "ok", `已保存范围外策略：${modeSelect.value}`);
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  }
  modeSelect.addEventListener("change", saveMode);

  // 添加条目
  const form = el("form", "form-actions");
  const input = document.createElement("input");
  input.type = "text";
  input.placeholder = "example.com / *.example.com / 10.0.0.0/8 / https://example.com:8443/api / GET,POST:example.com";
  const add = el("button", "primary", "＋ 添加条目");
  add.type = "submit";
  form.append(input, add);
  card.append(form);

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const next = input.value.trim();
    if (!next) {
      showNotice(notice, "bad", "请填写要加入范围的域名 / CIDR / URL / 端口 / 路径 / *");
      return;
    }
    if (entries.includes(next)) {
      showNotice(notice, "bad", `条目已存在：${next}`);
      return;
    }
    entries = [...entries, next];
    input.value = "";
    await saveEntries(`已添加条目 ${next}`);
  });

  async function load() {
    try {
      const payload = await api.settings();
      const items = payload.items ?? [];
      const scope = items.find((item) => item.key === "tools.target_scope");
      const mode = items.find((item) => item.key === "tools.target_scope_mode");
      try {
        const parsed = JSON.parse(scope?.value || "[]");
        entries = Array.isArray(parsed) ? parsed.map((item) => String(item)) : [];
      } catch {
        entries = [];
        showNotice(notice, "bad", "tools.target_scope 当前不是合法 JSON 数组，请先修正或清空");
      }
      modeSelect.value = mode?.value || "approval";
      renderEntries();
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  }

  load();
}

function mountApprovalHistoryCard(container) {
  const card = el("section", "card");
  card.append(el("h3", null, "最近审批决定（decided_by）"));
  card.append(
    el(
      "p",
      "hint",
      "记录每次审批由谁决定：human（人工）/ turbo（Turbo 自动放行）/ rule（硬拒规则）/ system / timeout。",
    ),
  );
  const actions = el("div", "form-actions");
  const refreshBtn = el("button", null, "刷新");
  refreshBtn.type = "button";
  actions.append(refreshBtn);
  const notice = el("div");
  const list = el("div", "rule-list");
  card.append(actions, notice, list);

  async function load() {
    try {
      const payload = await api.approvalHistory({ limit: 30 });
      list.textContent = "";
      const rows = payload.decisions ?? [];
      if (rows.length === 0) {
        list.append(el("div", "hint", "还没有审批决定记录"));
        return;
      }
      for (const item of rows) {
        const row = el("div", "rule-row");
        row.append(
          el("span", "badge", item.decided_by),
          el("span", "tag", item.decision),
          el(
            "div",
            "rule-detail",
            `${item.tool_name} · ${item.decided_by}${item.rule_hit ? ` · ${item.rule_hit}` : ""}${item.reason ? ` · ${item.reason}` : ""}`,
          ),
          el("span", "time", String(item.created_at ?? "").replace("T", " ").slice(0, 19)),
        );
        list.append(row);
      }
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  }

  refreshBtn.addEventListener("click", load);
  load();
  container.append(card);
}

function mountTrustCard(container) {
  const card = el("section", "card");
  card.append(el("h3", null, "工作空间（项目目录）信任"));
  card.append(
    el(
      "p",
      "hint",
      "工作空间目录（即项目目录）下的 .wind-chalk 配置（mcp.json / cli-tools.json / custom-tools.json / scripts / skills / prompt-templates）只有已信任才加载；信任键 = 目录 + 配置内容摘要，任一文件内容改动后旧信任自动失效。",
    ),
  );
  const list = el("div");
  const form = el("form", "form-grid");
  const field = el("label", "field");
  const caption = el("span", null, "工作空间目录（绝对路径）");
  const pickRow = el("div", "composer-actions");
  const input = document.createElement("input");
  input.type = "text";
  input.placeholder = "点击「选择目录…」用系统对话框选择工作空间目录";
  const pickButton = el("button", null, "选择目录…");
  pickButton.type = "button";
  pickRow.append(input, pickButton);
  field.append(caption, pickRow);
  const actions = el("div", "form-actions");
  const add = el("button", "primary", "信任此工作空间");
  add.type = "submit";
  actions.append(add);
  const notice = el("div");
  form.append(field, actions);
  card.append(list, form, notice);
  container.append(card);

  pickButton.addEventListener("click", async () => {
    const picked = await pickServerPath({
      kind: "dir",
      title: "选择要信任的工作空间（项目）目录",
    });
    if (picked) {
      input.value = picked;
    }
  });

  function renderTrust(records) {
    list.textContent = "";
    if (!records || records.length === 0) {
      list.append(el("div", "hint", "还没有信任任何工作空间目录"));
      return;
    }
    for (const record of records) {
      const row = el("div", "profile-row");
      const dir = el("strong", "name", record.dir);
      const digest = el("span", "tag", String(record.sha256 ?? "").slice(0, 12));
      digest.title = "工作空间配置内容摘要（配置改动后需重新信任）";
      const revoke = el("button", "danger", "撤销");
      revoke.addEventListener("click", async () => {
        try {
          const payload = await api.putTrust(record.dir, false);
          renderTrust(payload.trusted ?? []);
          showNotice(notice, "ok", `已撤销信任：${record.dir}`);
        } catch (error) {
          showNotice(notice, "bad", describeError(error));
        }
      });
      row.append(dir, digest, revoke);
      list.append(row);
    }
  }

  async function load() {
    try {
      const payload = await api.trust();
      renderTrust(payload.trusted ?? []);
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  }

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const dir = input.value.trim();
    if (!dir) {
      showNotice(notice, "bad", "请先选择工作空间目录");
      return;
    }
    try {
      const payload = await api.putTrust(dir, true);
      input.value = "";
      renderTrust(payload.trusted ?? []);
      showNotice(notice, "ok", `已信任工作空间：${dir}`);
    } catch (error) {
      showNotice(notice, "bad", describeError(error));
    }
  });

  load();
}
