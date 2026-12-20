/* 入口：拿 CSRF token、登录/setup、渲染路由、维护连接状态条。 */

import { api, setCsrfToken } from "./api.js";
import { onRouteChange } from "./router.js";
import { mountAppearance } from "./views/appearance.js";
import { mountBoard } from "./views/board.js";
import { mountChat } from "./views/chat.js";
import { mountChannelPage } from "./views/channel_page.js";
import { mountDiagnostics } from "./views/diagnostics.js";
import { mountManagers } from "./views/managers.js";
import { mountMemory } from "./views/memory.js";
import { mountModels } from "./views/models.js";
import { mountNotify } from "./views/notify.js";
import { mountLlmRecords } from "./views/llm_records.js";
import { mountReplay } from "./views/replay.js";
import { mountPlan } from "./views/plan.js";
import { mountResources } from "./views/resources.js";
import { mountRoles } from "./views/roles.js";
import { mountSecurity } from "./views/security.js";
import { mountSettings } from "./views/settings.js";
import { mountTools } from "./views/tools.js";
import { mountUsage } from "./views/usage.js";
import { loadAppearance } from "./views/ui.js";

// 先应用外观（主题/主色），避免首屏闪烁
loadAppearance();

const root = document.getElementById("app");
let dispose = null;

function setConnection(state) {
  const node = document.getElementById("conn");
  if (!node) {
    return;
  }
  const labels = {
    connecting: "连接中…",
    open: "已连接",
    reconnecting: "重连中…",
    closed: "未连接",
  };
  node.textContent = labels[state] ?? state;
  node.className = `status ${state === "open" ? "ok" : state === "closed" || state === "reconnecting" ? "bad" : ""}`;
}

function setActiveNav(name) {
  for (const [id, expected] of [
    ["nav-chat", "chat"],
    ["nav-board", "tasks"],
    ["nav-usage", "usage"],
    ["nav-llm-records", "llm-records"],
    ["nav-memory", "memory"],
    ["nav-diagnostics", "diagnostics"],
    ["nav-models", "models"],
    ["nav-roles", "roles"],
    ["nav-tools", "tools"],
    ["nav-notify", "notify"],
    ["nav-security", "security"],
    ["nav-resources", "resources"],
    ["nav-managers", "managers"],
    ["nav-appearance", "appearance"],
    ["nav-settings", "settings"],
  ]) {
    const node = document.getElementById(id);
    if (node) {
      node.classList.toggle("active", expected === name);
    }
  }
}

function renderRoute(route) {
  if (typeof dispose === "function") {
    try {
      dispose();
    } catch (error) {
      console.error("dispose failed", error);
    }
    dispose = null;
  }
  if (route.name === "settings") {
    setActiveNav("settings");
    dispose = mountSettings(root);
    return;
  }
  if (route.name === "models") {
    setActiveNav("models");
    dispose = mountModels(root);
    return;
  }
  if (route.name === "tools") {
    setActiveNav("tools");
    dispose = mountTools(root);
    return;
  }
  if (route.name === "security") {
    setActiveNav("security");
    dispose = mountSecurity(root);
    return;
  }
  if (route.name === "resources") {
    setActiveNav("resources");
    dispose = mountResources(root);
    return;
  }
  if (route.name === "managers") {
    setActiveNav("managers");
    dispose = mountManagers(root);
    return;
  }
  if (route.name === "appearance") {
    setActiveNav("appearance");
    dispose = mountAppearance(root);
    return;
  }
  if (route.name === "tasks") {
    setActiveNav("tasks");
    dispose = mountBoard(root, { sessionId: route.sessionId });
    return;
  }
  if (route.name === "roles") {
    setActiveNav("roles");
    dispose = mountRoles(root);
    return;
  }
  if (route.name === "usage") {
    setActiveNav("usage");
    dispose = mountUsage(root);
    return;
  }
  if (route.name === "llm-records") {
    setActiveNav("llm-records");
    dispose = mountLlmRecords(root);
    return;
  }
  if (route.name === "notify") {
    setActiveNav("notify");
    dispose = mountNotify(root);
    return;
  }
  if (route.name === "memory") {
    setActiveNav("memory");
    dispose = mountMemory(root);
    return;
  }
  if (route.name === "diagnostics") {
    setActiveNav("diagnostics");
    dispose = mountDiagnostics(root);
    return;
  }
  if (route.name === "channel") {
    setActiveNav("chat");
    dispose = mountChannelPage(root, { sessionId: route.sessionId });
    return;
  }
  if (route.name === "replay") {
    setActiveNav("chat");
    dispose = mountReplay(root, { runId: route.runId });
    return;
  }
  if (route.name === "plan") {
    setActiveNav("chat");
    dispose = mountPlan(root, {
      sessionId: route.sessionId,
      highlightEvidence: route.highlightEvidence ?? null,
    });
    return;
  }
  setActiveNav("chat");
  dispose = mountChat(root, {
    sessionId: route.sessionId,
    focusChannel: Boolean(route.focusChannel),
    onSessionChange: (id) => {
      window.location.hash = id ? `#/chat/${encodeURIComponent(id)}` : "#/";
    },
    onConnection: setConnection,
  });
}

async function showVersion() {
  try {
    const version = await api.version();
    const node = document.getElementById("version");
    if (node) {
      node.textContent = `v${version.version} · schema v${version.schema_version}`;
    }
  } catch (error) {
    console.error("version failed", error);
  }
}

/// 首次 setup / 登录表单（需登录模式：非回环绑定或 auth=required）。
function renderAuthScreen(mode) {
  document.body.classList.add("auth-mode");
  root.textContent = "";
  const card = document.createElement("section");
  card.className = "card auth-card";
  const title = document.createElement("h3");
  title.textContent = mode === "setup" ? "首次设置管理员账户" : "需要登录";
  const hint = document.createElement("p");
  hint.className = "hint";
  hint.textContent =
    mode === "setup"
      ? "当前为需登录模式且尚无账户：填入服务启动时打印的一次性 setup 令牌，建立第一个管理员。"
      : "当前绑定非回环地址或 auth=required：请用本地账户登录（会话 cookie 有效期 7 天）。";

  const form = document.createElement("form");
  form.className = "form-grid";
  const usernameLabel = document.createElement("label");
  usernameLabel.className = "field";
  const usernameCaption = document.createElement("span");
  usernameCaption.textContent = "用户名";
  const usernameInput = document.createElement("input");
  usernameInput.type = "text";
  usernameInput.autocomplete = "username";
  usernameLabel.append(usernameCaption, usernameInput);
  const passwordLabel = document.createElement("label");
  passwordLabel.className = "field";
  const passwordCaption = document.createElement("span");
  passwordCaption.textContent = mode === "setup" ? "口令（至少 10 位）" : "口令";
  const passwordInput = document.createElement("input");
  passwordInput.type = "password";
  passwordInput.autocomplete = mode === "setup" ? "new-password" : "current-password";
  passwordLabel.append(passwordCaption, passwordInput);
  form.append(usernameLabel, passwordLabel);

  let tokenInput = null;
  if (mode === "setup") {
    const tokenLabel = document.createElement("label");
    tokenLabel.className = "field";
    const tokenCaption = document.createElement("span");
    tokenCaption.textContent = "一次性 setup 令牌";
    tokenInput = document.createElement("input");
    tokenInput.type = "text";
    tokenInput.autocomplete = "off";
    tokenLabel.append(tokenCaption, tokenInput);
    form.append(tokenLabel);
  }

  const actions = document.createElement("div");
  actions.className = "form-actions";
  const submit = document.createElement("button");
  submit.type = "submit";
  submit.className = "primary";
  submit.textContent = mode === "setup" ? "创建管理员并登录" : "登录";
  actions.append(submit);
  const notice = document.createElement("div");
  form.append(actions);
  card.append(title, hint, form, notice);
  root.append(card);

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    submit.disabled = true;
    notice.textContent = "";
    try {
      if (mode === "setup") {
        await api.setup({
          username: usernameInput.value.trim(),
          password: passwordInput.value,
          setup_token: tokenInput.value.trim(),
        });
      } else {
        await api.login({
          username: usernameInput.value.trim(),
          password: passwordInput.value,
        });
      }
      await boot();
    } catch (error) {
      const node = document.createElement("div");
      node.className = "notice bad";
      node.textContent = error.message;
      notice.append(node);
      submit.disabled = false;
    }
  });
}

/// 需登录模式下在左侧底部放一个「退出登录」按钮。
function addLogoutButton() {
  const bar = document.querySelector(".nav-foot");
  if (!bar || document.getElementById("logout")) {
    return;
  }
  const button = document.createElement("button");
  button.id = "logout";
  button.className = "danger";
  button.textContent = "退出登录";
  button.addEventListener("click", async () => {
    try {
      await api.logout();
    } catch (error) {
      console.error("logout failed", error);
    }
    window.location.reload();
  });
  bar.append(button);
}

async function boot() {
  try {
    const me = await api.me();
    setCsrfToken(me.csrfToken);
    if (me.needs_setup) {
      renderAuthScreen("setup");
      return;
    }
    if (me.auth_required && !me.authenticated) {
      renderAuthScreen("login");
      return;
    }
    document.body.classList.remove("auth-mode");
    if (me.auth_required) {
      addLogoutButton();
    }
  } catch (error) {
    console.error("auth/me failed", error);
  }
  await showVersion();
  onRouteChange(renderRoute);
}

boot();
