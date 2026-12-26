/* 模型页：Model Profile 管理（新增 / 编辑 / 激活 / 测试 / 删除）。
 * - 必填字段前端校验 + 逐字段提示 + 服务端校验错误映射回字段
 * - 思考链强度（profile.thinking：low/medium/high → Anthropic thinking budget / OpenAI reasoning_effort）
 */

import { api } from "../api.js";
import { el, pageHeader } from "./ui.js";

const PRESETS = [
  { value: "", label: "（不指定）" },
  { value: "llama_cpp", label: "llama.cpp (llama-server)" },
  { value: "ollama", label: "Ollama" },
  { value: "lmstudio", label: "LM Studio" },
  { value: "deepseek", label: "DeepSeek" },
];

const PRESET_DEFAULTS = {
  llama_cpp: {
    base_url: "http://127.0.0.1:8080/v1",
    model: "qwen3-coder",
    context_window: 32768,
    model_max_context: 32768,
    cache: "automatic",
  },
  ollama: {
    base_url: "http://127.0.0.1:11434/v1",
    model: "qwen3-coder",
    context_window: 32768,
    model_max_context: 32768,
    cache: "automatic",
  },
  lmstudio: {
    base_url: "http://127.0.0.1:1234/v1",
    context_window: 32768,
    cache: "automatic",
  },
  deepseek: {
    base_url: "https://api.deepseek.com/v1",
    model: "deepseek-chat",
    context_window: 65536,
    model_max_context: 65536,
    cache: "automatic",
  },
};

const CACHE_MODES = [
  { value: "automatic", label: "automatic（自动复用前缀）" },
  { value: "explicit", label: "explicit（显式断点）" },
  { value: "none", label: "none（不支持）" },
];

const THINKING_LEVELS = [
  { value: "", label: "默认（不开启思考链）" },
  { value: "low", label: "低（low）" },
  { value: "medium", label: "中（medium）" },
  { value: "high", label: "高（high）" },
];

/// 判断 base_url 是否指向本机/内网（与后端「本地 profile」校验一致）。
function isLocalBaseUrl(baseUrl) {
  let host = "";
  try {
    host = new URL(baseUrl).hostname.toLowerCase();
  } catch {
    return false;
  }
  if (host === "localhost" || host === "0.0.0.0" || host === "::1" || host === "[::1]") {
    return true;
  }
  if (/^127\./.test(host) || /^10\./.test(host) || /^192\.168\./.test(host)) {
    return true;
  }
  const private172 = host.match(/^172\.(\d+)\./);
  return Boolean(private172 && Number(private172[1]) >= 16 && Number(private172[1]) <= 31);
}

export function mountModels(root) {
  const view = { profiles: [], active: null, activeNames: [], editingId: null, notice: null, minLocalWindow: 32000 };

  root.textContent = "";
  const container = document.createElement("div");
  container.className = "settings";
  container.append(pageHeader("模型", "模型 profile 管理：添加 / 编辑 / 激活 / 测试 / 删除。API key 只写不读（加密保存在主目录）。"));
  root.append(container);

  const listCard = document.createElement("section");
  listCard.className = "card";
  const listTitle = document.createElement("h3");
  listTitle.textContent = "模型 Profile";
  const listBox = document.createElement("div");
  const listNotice = document.createElement("div");
  listCard.append(listTitle, listBox, listNotice);
  listCard.append(
    el(
      "p",
      "hint",
      "支持多模型同时激活：点「激活」把模型加入激活集合（可多个），最新激活的作为默认模型（未绑定角色/新会话兜底）；每个模型都可点「取消激活」。",
    ),
  );

  const formCard = document.createElement("section");
  formCard.className = "card";
  const formTitle = document.createElement("h3");
  formTitle.textContent = "新增 / 编辑模型";
  formCard.append(formTitle);

  const form = document.createElement("form");
  form.className = "form-grid";
  form.noValidate = true;
  const fields = buildFields();
  for (const field of fields.all) {
    form.append(field.wrapper);
  }
  const actions = document.createElement("div");
  actions.className = "form-actions";
  const saveButton = document.createElement("button");
  saveButton.className = "primary";
  saveButton.type = "submit";
  saveButton.textContent = "保存模型";
  const resetButton = document.createElement("button");
  resetButton.type = "button";
  resetButton.textContent = "清空表单";
  const formHint = document.createElement("span");
  formHint.className = "hint";
  actions.append(saveButton, resetButton, formHint);
  // 动作区必须放进 <form>，否则点击保存不会触发 submit
  form.append(actions);
  const noticeBox = document.createElement("div");
  formCard.append(form, noticeBox);

  container.append(listCard, formCard);

  // 读取后端的本地最小上下文窗口（executor.local_min_context_window）
  api
    .settings()
    .then((payload) => {
      const spec = (payload.items ?? []).find((item) => item.key === "executor.local_min_context_window");
      if (spec && Number.isFinite(Number(spec.value))) {
        view.minLocalWindow = Number(spec.value);
      }
    })
    .catch(() => {});

  // ---------------- 表单字段 ----------------
  function buildFields() {
    const all = [];
    function add(name, label, input, options = {}) {
      const wrapper = document.createElement("label");
      wrapper.className = `field${options.wide ? " wide" : ""}`;
      const caption = document.createElement("span");
      caption.textContent = options.required ? `${label} *` : label;
      const errorNode = document.createElement("span");
      errorNode.className = "field-error";
      errorNode.hidden = true;
      wrapper.append(caption, input, errorNode);
      all.push({ name, wrapper, input, errorNode, ...options });
      return input;
    }
    function textInput(placeholder) {
      const input = document.createElement("input");
      input.type = "text";
      input.placeholder = placeholder ?? "";
      return input;
    }
    function selectInput(values) {
      const select = document.createElement("select");
      for (const item of values) {
        const option = document.createElement("option");
        option.value = item.value;
        option.textContent = item.label;
        select.append(option);
      }
      return select;
    }
    const inputs = {
      name: add("name", "名称（唯一）", textInput("local-qwen / deepseek"), { required: true }),
      protocol: add("protocol", "协议", selectInput([{ value: "openai", label: "openai 兼容" }])),
      preset: add("preset", "厂商预设（自动填默认值）", selectInput(PRESETS)),
      base_url: add("base_url", "Base URL", textInput("http://127.0.0.1:8080/v1"), { wide: true, required: true }),
      model: add("model", "模型 ID", textInput("qwen3-coder / deepseek-chat"), { required: true }),
      api_key: add("api_key", "API Key（只写不读；留空表示不改）", passwordInput()),
      api_key_env: add("api_key_env", "或环境变量名", textInput("DEEPSEEK_API_KEY")),
      context_window: add("context_window", "有效工作窗口 context_window（本地模型必填）", numberInput("32768")),
      model_max_context: add("model_max_context", "物理上限 model_max_context", numberInput("32768")),
      max_output: add("max_output", "max_output", numberInput()),
      temperature: add("temperature", "temperature", numberInput("0.2")),
      num_ctx: add("num_ctx", "params.num_ctx（本地建议填写）", numberInput()),
      cache: add("cache", "caps.cache（前缀缓存）", selectInput(CACHE_MODES)),
      thinking: add("thinking", "思考链强度", selectInput(THINKING_LEVELS)),
      // 计价字段（每 1M token，币种默认 USD）：输入缓存命中 / 输入未命中缓存 / 缓存写入 / 输出
      pricing_currency: add("pricing_currency", "计价币种", textInput("USD")),
      pricing_input_cache_hit: add("pricing_input_cache_hit", "单价：输入·缓存命中（/1M）", numberInput("0.07")),
      pricing_input_cache_miss: add("pricing_input_cache_miss", "单价：输入·未命中缓存（/1M）", numberInput("0.27")),
      pricing_cache_write: add("pricing_cache_write", "单价：缓存写入（/1M）", numberInput("0.27")),
      pricing_output: add("pricing_output", "单价：输出（/1M）", numberInput("1.10")),
    };
    return { all, ...inputs };
  }

  function passwordInput() {
    const input = document.createElement("input");
    input.type = "password";
    input.autocomplete = "new-password";
    return input;
  }

  function numberInput(placeholder) {
    const input = document.createElement("input");
    input.type = "number";
    input.step = "any";
    input.placeholder = placeholder ?? "";
    return input;
  }

  function fieldByName(name) {
    return fields.all.find((field) => field.name === name);
  }

  function setFieldError(name, message) {
    const field = fieldByName(name);
    if (!field) return;
    field.wrapper.classList.toggle("invalid", Boolean(message));
    field.errorNode.textContent = message || "";
    field.errorNode.hidden = !message;
    if (message) {
      field.input.setAttribute("aria-invalid", "true");
    } else {
      field.input.removeAttribute("aria-invalid");
    }
  }

  function clearFieldErrors() {
    for (const field of fields.all) {
      setFieldError(field.name, "");
    }
  }

  function showNotice(kind, text) {
    noticeBox.textContent = "";
    if (!text) return;
    const node = document.createElement("div");
    node.className = `notice ${kind}`;
    node.textContent = text;
    noticeBox.append(node);
  }

  // ---------------- 校验 ----------------
  function validateForm() {
    clearFieldErrors();
    const errors = {};
    const name = fields.name.value.trim();
    if (!name) {
      errors.name = "名称必填（如 local-qwen）";
    }
    const baseUrl = fields.base_url.value.trim();
    if (!baseUrl) {
      errors.base_url = "Base URL 必填（如 http://127.0.0.1:8080/v1）";
    } else if (!/^https?:\/\//i.test(baseUrl)) {
      errors.base_url = "Base URL 必须以 http:// 或 https:// 开头";
    }
    const model = fields.model.value.trim();
    if (!model) {
      errors.model = "模型 ID 必填（如 qwen3-coder / deepseek-chat）";
    }
    const numeric = {
      context_window: fields.context_window.value.trim(),
      model_max_context: fields.model_max_context.value.trim(),
      max_output: fields.max_output.value.trim(),
      temperature: fields.temperature.value.trim(),
      num_ctx: fields.num_ctx.value.trim(),
    };
    for (const [key, raw] of Object.entries(numeric)) {
      if (raw !== "" && !Number.isFinite(Number(raw))) {
        errors[key] = "请输入数字";
      }
    }
    const local = isLocalBaseUrl(baseUrl);
    if (local && !errors.base_url) {
      const minWindow = view.minLocalWindow;
      const windowRaw = numeric.context_window;
      if (windowRaw === "") {
        errors.context_window = `本地端点必须填写 context_window（≥ ${minWindow}，如 32768）`;
      } else if (Number.isFinite(Number(windowRaw)) && Number(windowRaw) < minWindow) {
        errors.context_window = `本地端点 context_window 必须 ≥ ${minWindow}`;
      }
      if (fields.cache.value === "none") {
        errors.cache = "本地 profile 必须启用前缀缓存（automatic 或 explicit）";
      }
    }
    if (
      numeric.model_max_context !== "" &&
      numeric.context_window !== "" &&
      Number.isFinite(Number(numeric.model_max_context)) &&
      Number.isFinite(Number(numeric.context_window)) &&
      Number(numeric.model_max_context) < Number(numeric.context_window)
    ) {
      errors.model_max_context = "model_max_context 不能小于 context_window";
    }
    return errors;
  }

  function applyErrors(errors, summaryPrefix) {
    const keys = Object.keys(errors);
    if (keys.length === 0) {
      return false;
    }
    for (const [key, message] of Object.entries(errors)) {
      setFieldError(key, message);
    }
    showNotice("bad", `${summaryPrefix}${keys.map((key) => `${key}: ${errors[key]}`).join("；")}`);
    const first = fieldByName(keys[0]);
    first?.input?.focus?.();
    return true;
  }

  // 服务端校验错误（error.problems）映射回字段
  function mapServerProblems(error) {
    const errors = {};
    for (const problem of error?.problems ?? []) {
      const rawField = String(problem.field ?? "");
      if (!rawField) continue;
      let key = rawField.split(".")[0];
      if (rawField === "params.num_ctx") key = "num_ctx";
      if (rawField === "caps.cache") key = "cache";
      if (rawField === "caps.thinking") key = "thinking";
      if (rawField.startsWith("pricing.")) key = rawField.replace(".", "_");
      if (!fieldByName(key)) key = rawField;
      errors[key] = problem.message;
    }
    return errors;
  }

  // ---------------- 读写表单 ----------------
  function readForm() {
    const body = {
      name: fields.name.value.trim(),
      protocol: fields.protocol.value,
      base_url: fields.base_url.value.trim(),
      model: fields.model.value.trim(),
      caps: { cache: fields.cache.value },
    };
    const preset = fields.preset.value;
    if (preset) {
      body.preset = preset;
    }
    for (const [key, field] of [
      ["context_window", fields.context_window],
      ["model_max_context", fields.model_max_context],
      ["max_output", fields.max_output],
      ["temperature", fields.temperature],
    ]) {
      const raw = field.value.trim();
      if (raw !== "") {
        body[key] = Number(raw);
      }
    }
    const envName = fields.api_key_env.value.trim();
    if (envName) {
      body.api_key_env = envName;
    }
    const key = fields.api_key.value;
    if (key !== "") {
      body.api_key = key;
    }
    const numCtx = fields.num_ctx.value.trim();
    if (numCtx !== "") {
      body.params = { num_ctx: Number(numCtx) };
    } else {
      body.params = {};
    }
    const thinking = fields.thinking.value;
    if (thinking) {
      body.thinking = thinking;
    } else if (view.editingId != null) {
      body.thinking = null;
    }
    // 计价字段：全部留空 = 不自定义（按内置目录价估算）；填了任一价即可保存
    const pricing = {
      currency: fields.pricing_currency.value.trim() || "USD",
    };
    let hasPricing = false;
    for (const [field, key] of [
      [fields.pricing_input_cache_hit, "input_cache_hit"],
      [fields.pricing_input_cache_miss, "input_cache_miss"],
      [fields.pricing_cache_write, "cache_write"],
      [fields.pricing_output, "output"],
    ]) {
      const raw = field.value.trim();
      if (raw !== "") {
        const value = Number(raw);
        if (Number.isFinite(value) && value >= 0) {
          pricing[key] = value;
          hasPricing = true;
        }
      }
    }
    if (hasPricing) {
      body.pricing = pricing;
    } else if (view.editingId != null) {
      body.pricing = null;
    }
    body.enabled = true;
    return body;
  }

  function fillForm(profile) {
    view.editingId = profile ? profile.id : null;
    clearFieldErrors();
    fields.name.value = profile?.name ?? "";
    // 名称被角色绑定/会话绑定/激活列表按字符串引用：编辑时禁止改名。
    fields.name.disabled = Boolean(profile);
    fields.protocol.value = profile?.protocol ?? "openai";
    fields.preset.value = profile?.preset ?? "";
    fields.base_url.value = profile?.base_url ?? "";
    fields.model.value = profile?.model ?? "";
    fields.api_key.value = "";
    fields.api_key_env.value = profile?.api_key_env ?? "";
    fields.context_window.value = profile?.context_window ?? "";
    fields.model_max_context.value = profile?.model_max_context ?? "";
    fields.max_output.value = profile?.max_output ?? "";
    fields.temperature.value = profile?.temperature ?? "";
    fields.num_ctx.value = profile?.params?.num_ctx ?? "";
    fields.cache.value = profile?.caps?.cache ?? "automatic";
    fields.thinking.value = profile?.thinking ?? "";
    fields.pricing_currency.value = profile?.pricing?.currency ?? "USD";
    fields.pricing_input_cache_hit.value = profile?.pricing?.input_cache_hit ?? "";
    fields.pricing_input_cache_miss.value = profile?.pricing?.input_cache_miss ?? "";
    fields.pricing_cache_write.value = profile?.pricing?.cache_write ?? "";
    fields.pricing_output.value = profile?.pricing?.output ?? "";
    formTitle.textContent = profile ? `编辑模型：${profile.name}（名称不可修改）` : "新增 / 编辑模型";
    if (profile?.has_key) {
      formHint.textContent = "该 profile 已存有密钥（留空表示保持原密钥）";
    } else {
      formHint.textContent = "";
    }
  }

  // 选择预设时自动补默认值（只填空字段，不覆盖已填内容）
  fields.preset.addEventListener("change", () => {
    const preset = fields.preset.value;
    const defaults = PRESET_DEFAULTS[preset];
    if (!defaults) return;
    for (const [key, value] of Object.entries(defaults)) {
      const field = fields[key];
      if (!field) continue;
      if (field.value === "") {
        field.value = value;
      }
    }
    formHint.textContent = `已按预设 ${preset} 填充空字段，可继续修改`;
  });

  // ---------------- 列表渲染 ----------------
  function renderList() {
    listBox.textContent = "";
    if (view.profiles.length === 0) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = "还没有模型：在下面添加一个 OpenAI 兼容端点（本地 llama.cpp / Ollama 或云端）。";
      listBox.append(empty);
      return;
    }
    for (const profile of view.profiles) {
      const row = document.createElement("div");
      row.className = "profile-row";
      const name = document.createElement("span");
      name.className = "name";
      name.textContent = profile.name;
      const detail = document.createElement("span");
      detail.className = "tag";
      const pricing = profile.pricing;
      const pricingText = pricing && (pricing.input_cache_miss != null || pricing.output != null)
        ? ` · 计价(${pricing.currency || "USD"}/1M)：未命中 ${pricing.input_cache_miss ?? "-"} / 命中 ${pricing.input_cache_hit ?? "-"} / 缓存写 ${pricing.cache_write ?? "-"} / 输出 ${pricing.output ?? "-"}`
        : " · 计价：未定价（成本不估算）";
      detail.textContent = `${profile.model} @ ${profile.base_url}${profile.has_key ? " · 已存密钥" : " · 无密钥"}${profile.thinking ? ` · 思考链=${profile.thinking}` : ""}${pricingText}`;
      const isActive = view.activeNames.includes(profile.name);
      const active = document.createElement("span");
      active.className = "badge";
      active.textContent = view.active === profile.name && isActive
        ? "默认激活"
        : isActive
          ? "已激活"
          : profile.is_local
            ? "本地"
            : "云端";
      row.append(name, active, detail, document.createElement("span"));
      row.lastChild.className = "grow";

      const activate = document.createElement("button");
      activate.textContent = isActive ? "取消激活" : "激活";
      activate.title = isActive ? "从已激活模型集合中移除" : "加入已激活集合（支持多模型同时激活）";
      activate.addEventListener("click", async () => {
        await guard(async () => {
          const payload = isActive
            ? await api.deactivateProfile(profile.id)
            : await api.activateProfile(profile.id);
          view.notice = {
            kind: "ok",
            text: isActive
              ? `已取消激活 ${profile.name}（当前激活 ${payload.active_names?.length ?? 0} 个）`
              : `已激活 ${profile.name}（当前激活 ${payload.active_names?.length ?? 0} 个）`,
          };
          await reload();
        });
      });

      const test = document.createElement("button");
      test.textContent = "测试";
      test.addEventListener("click", async () => {
        await guard(async () => {
          listNotice.className = "notice";
          listNotice.textContent = `正在测试 ${profile.name}…`;
          const payload = await api.testProfile(profile.id);
          const report = payload.report;
          if (report.ok) {
            view.notice = {
              kind: "ok",
              text: `${profile.name} 可用：总耗时 ${report.latency_ms} ms，首字节 ${report.first_byte_ms ?? "?"} ms`,
            };
          } else {
            view.notice = {
              kind: "bad",
              text: `${profile.name} 失败（${report.error_code ?? "unknown"}）：${report.error ?? ""}`,
            };
          }
          renderNotices();
        });
      });

      const edit = document.createElement("button");
      edit.textContent = "编辑";
      edit.addEventListener("click", () => fillForm(profile));

      const remove = document.createElement("button");
      remove.className = "danger";
      remove.textContent = "删除";
      remove.addEventListener("click", async () => {
        await guard(async () => {
          try {
            await api.deleteProfile(profile.id);
          } catch (error) {
            if (error?.status !== 409) {
              throw error;
            }
            if (!window.confirm(`${error.message}\n\n是否一键解绑所有角色/会话引用并删除「${profile.name}」？`)) {
              return;
            }
            await api.deleteProfileCascade(profile.id);
          }
          view.notice = { kind: "ok", text: `已删除 ${profile.name}` };
          if (view.editingId === profile.id) {
            fillForm(null);
          }
          await reload();
        });
      });

      row.append(activate, test, edit, remove);
      listBox.append(row);
    }
  }

  function renderNotices() {
    showNotice(view.notice?.kind ?? "ok", view.notice?.text ?? "");
  }

  async function guard(action) {
    try {
      await action();
    } catch (error) {
      const mapped = mapServerProblems(error);
      if (Object.keys(mapped).length > 0) {
        applyErrors(mapped, "保存失败（校验未通过）：");
        view.notice = null;
        return;
      }
      view.notice = { kind: "bad", text: error.message };
      renderNotices();
    }
  }

  async function reload() {
    const payload = await api.listProfiles();
    view.profiles = payload.profiles ?? [];
    view.active = payload.active ?? null;
    view.activeNames = payload.active_names ?? (view.active ? [view.active] : []);
    renderList();
    renderNotices();
  }

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const errors = validateForm();
    if (applyErrors(errors, "请补全必填项 / 修正错误：")) {
      view.notice = null;
      return;
    }
    await guard(async () => {
      const body = readForm();
      if (view.editingId == null) {
        await api.createProfile(body);
        view.notice = { kind: "ok", text: `已创建 ${body.name}` };
      } else {
        await api.updateProfile(view.editingId, body);
        view.notice = { kind: "ok", text: `已更新 ${body.name}` };
      }
      fillForm(null);
      await reload();
    });
  });

  resetButton.addEventListener("click", () => {
    fillForm(null);
    view.notice = null;
    renderNotices();
  });

  fillForm(null);
  guard(reload);

  return () => {};
}
