/* 入口：拿 CSRF token、登录/setup、渲染路由、维护连接状态条。 */

import { api, setCsrfToken } from "./api.js";
import { onRouteChange } from "./router.js";
import { NAV_IDS, mountRoute, navFor } from "./routes.js";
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
  for (const nav of NAV_IDS) {
    const node = document.getElementById(`nav-${nav}`);
    if (node) {
      node.classList.toggle("active", nav === name);
    }
  }
}

const routeContext = {
  onSessionChange: (id) => {
    window.location.hash = id ? `#/chat/${encodeURIComponent(id)}` : "#/";
  },
  onConnection: setConnection,
};

function renderRoute(route) {
  if (typeof dispose === "function") {
    try {
      dispose();
    } catch (error) {
      console.error("dispose failed", error);
    }
    dispose = null;
  }
  setActiveNav(navFor(route.name));
  dispose = mountRoute(route, root, routeContext);
}

async function showVersion() {
  try {
    const version = await api.version();
    const nameNode = document.getElementById("brand-name");
    const node = document.getElementById("version");
    if (nameNode) {
      nameNode.textContent = `wind-chalk v${version.version}`;
    }
    if (node) {
      node.textContent = `schema v${version.schema_version}`;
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
