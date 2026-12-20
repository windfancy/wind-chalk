/* hash 路由（§8：不用服务端回退）。 */

export function currentRoute() {
  const hash = window.location.hash.replace(/^#/, "");
  if (!hash || hash === "/") {
    return { name: "chat", sessionId: null };
  }
  const parts = hash.split("/").filter(Boolean);
  if (parts[0] === "settings") {
    return { name: "settings" };
  }
  if (parts[0] === "models") {
    return { name: "models" };
  }
  if (parts[0] === "tools") {
    return { name: "tools" };
  }
  if (parts[0] === "security") {
    return { name: "security" };
  }
  if (parts[0] === "resources") {
    return { name: "resources" };
  }
  if (parts[0] === "managers") {
    return { name: "managers" };
  }
  if (parts[0] === "appearance") {
    return { name: "appearance" };
  }
  if (parts[0] === "roles") {
    return { name: "roles" };
  }
  if (parts[0] === "tasks") {
    return { name: "tasks", sessionId: parts[1] ? decodeURIComponent(parts[1]) : null };
  }
  if (parts[0] === "usage") {
    return { name: "usage" };
  }
  if (parts[0] === "llm-records") {
    return { name: "llm-records" };
  }
  if (parts[0] === "notify") {
    return { name: "notify" };
  }
  if (parts[0] === "memory") {
    return { name: "memory" };
  }
  if (parts[0] === "diagnostics") {
    return { name: "diagnostics" };
  }
  if (parts[0] === "channel" && parts[1]) {
    return { name: "channel", sessionId: decodeURIComponent(parts[1]) };
  }
  if (parts[0] === "replay" && parts[1]) {
    return { name: "replay", runId: decodeURIComponent(parts[1]) };
  }
  if (parts[0] === "plan") {
    const query = parts[2] ?? "";
    const evidenceIndex = query.indexOf("ev=");
    return {
      name: "plan",
      sessionId: parts[1] ? decodeURIComponent(parts[1]) : null,
      highlightEvidence: evidenceIndex >= 0 ? decodeURIComponent(query.slice(evidenceIndex + 3)) : null,
    };
  }
  if (parts[0] === "chat") {
    return { name: "chat", sessionId: parts[1] ? decodeURIComponent(parts[1]) : null };
  }
  return { name: "chat", sessionId: null };
}

export function navigate(hash) {
  if (window.location.hash === hash) {
    window.dispatchEvent(new HashChangeEvent("hashchange"));
    return;
  }
  window.location.hash = hash;
}

export function onRouteChange(handler) {
  window.addEventListener("hashchange", () => handler(currentRoute()));
  handler(currentRoute());
}
