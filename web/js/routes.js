/* 路由表（0.2.0 集中）：hash 解析、导航高亮、页面挂载都从这里取。
 * 新增页面：在 ROUTES 加一条（name / nav / parse / mount）+ 在 index.html 加对应导航链接。 */

import { mountAppearance } from "./views/appearance.js";
import { mountAssets } from "./views/assets.js";
import { mountBoard } from "./views/board.js";
import { mountChannelPage } from "./views/channel_page.js";
import { mountChat } from "./views/chat.js";
import { mountDiagnostics } from "./views/diagnostics.js";
import { mountLlmRecords } from "./views/llm_records.js";
import { mountManagers } from "./views/managers.js";
import { mountMemory } from "./views/memory.js";
import { mountModels } from "./views/models.js";
import { mountNotify } from "./views/notify.js";
import { mountPlan } from "./views/plan.js";
import { mountReplay } from "./views/replay.js";
import { mountResources } from "./views/resources.js";
import { mountReview } from "./views/review.js";
import { mountRoles } from "./views/roles.js";
import { mountSecurity } from "./views/security.js";
import { mountSettings } from "./views/settings.js";
import { mountTools } from "./views/tools.js";
import { mountUsage } from "./views/usage.js";

function decode(part) {
  return part ? decodeURIComponent(part) : null;
}

/// 计划页支持 `#/plan/:sessionId?ev=<evidenceId>` 形式的高亮参数。
function parsePlan(parts) {
  const query = parts[2] ?? "";
  const index = query.indexOf("ev=");
  return {
    sessionId: decode(parts[1]),
    highlightEvidence: index >= 0 ? decodeURIComponent(query.slice(index + 3)) : null,
  };
}

/// 全部路由。`nav` 对应 index.html 里的导航链接 id（去掉 `nav-` 前缀），用于高亮。
export const ROUTES = [
  {
    name: "chat",
    nav: "chat",
    parse: (parts) => ({ sessionId: decode(parts[1]) }),
    mount: (root, route, ctx) =>
      mountChat(root, {
        sessionId: route.sessionId,
        focusChannel: Boolean(route.focusChannel),
        onSessionChange: ctx.onSessionChange,
        onConnection: ctx.onConnection,
      }),
  },
  {
    name: "tasks",
    nav: "board",
    parse: (parts) => ({ sessionId: decode(parts[1]) }),
    mount: (root, route) => mountBoard(root, { sessionId: route.sessionId }),
  },
  { name: "review", nav: "review", mount: (root) => mountReview(root) },
  { name: "usage", nav: "usage", mount: (root) => mountUsage(root) },
  {
    name: "llm-records",
    nav: "llm-records",
    mount: (root) => mountLlmRecords(root),
  },
  { name: "memory", nav: "memory", mount: (root) => mountMemory(root) },
  {
    name: "diagnostics",
    nav: "diagnostics",
    mount: (root) => mountDiagnostics(root),
  },
  { name: "models", nav: "models", mount: (root) => mountModels(root) },
  { name: "roles", nav: "roles", mount: (root) => mountRoles(root) },
  { name: "tools", nav: "tools", mount: (root) => mountTools(root) },
  { name: "notify", nav: "notify", mount: (root) => mountNotify(root) },
  { name: "security", nav: "security", mount: (root) => mountSecurity(root) },
  {
    name: "resources",
    nav: "resources",
    mount: (root) => mountResources(root),
  },
  { name: "managers", nav: "managers", mount: (root) => mountManagers(root) },
  {
    name: "appearance",
    nav: "appearance",
    mount: (root) => mountAppearance(root),
  },
  { name: "settings", nav: "settings", mount: (root) => mountSettings(root) },
  {
    name: "channel",
    nav: "channel",
    parse: (parts) => ({ sessionId: decode(parts[1]) }),
    mount: (root, route) => mountChannelPage(root, { sessionId: route.sessionId }),
  },
  {
    name: "replay",
    nav: "replay",
    parse: (parts) => ({ runId: decode(parts[1]) }),
    mount: (root, route) => mountReplay(root, { runId: route.runId }),
  },
  {
    name: "assets",
    nav: "assets",
    parse: () => ({}),
    mount: (root) => mountAssets(root),
  },
  {
    name: "plan",
    nav: "chat",
    parse: parsePlan,
    mount: (root, route) =>
      mountPlan(root, {
        sessionId: route.sessionId,
        highlightEvidence: route.highlightEvidence ?? null,
      }),
  },
];

/// 把 `window.location.hash` 解析成 `{ name, ...params }`；未知路径回落到工作台。
export function parseHash(hash) {
  const cleaned = String(hash ?? "").replace(/^#/, "");
  if (!cleaned || cleaned === "/") {
    return { name: "chat", sessionId: null };
  }
  const parts = cleaned.split("/").filter(Boolean);
  const def = ROUTES.find((route) => route.name === parts[0]);
  if (!def) {
    return { name: "chat", sessionId: null };
  }
  return { name: def.name, ...(def.parse ? def.parse(parts) : {}) };
}

/// 该路由要高亮的导航 id（`null` = 不高亮）。
export function navFor(routeName) {
  return ROUTES.find((route) => route.name === routeName)?.nav ?? "chat";
}

/// 全部导航 id（去重，供高亮时复位）。
export const NAV_IDS = [...new Set(ROUTES.map((route) => route.nav).filter(Boolean))];

/// 挂载路由页面，返回 dispose 回调。
export function mountRoute(route, root, ctx = {}) {
  const def = ROUTES.find((item) => item.name === route.name) ?? ROUTES[0];
  return def.mount(root, route, ctx);
}
