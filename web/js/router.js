/* hash 路由（§8：不用服务端回退）。解析表在 routes.js。 */

import { parseHash } from "./routes.js";

export function currentRoute() {
  return parseHash(window.location.hash);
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
