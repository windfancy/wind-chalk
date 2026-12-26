/* fetch 封装：统一错误信封、自动带 CSRF、请求超时。 */

const state = {
  csrfToken: "",
};

export class ApiError extends Error {
  constructor(status, payload) {
    const code = payload?.error?.code ?? `HTTP_${status}`;
    const message = payload?.error?.message ?? `请求失败（HTTP ${status}）`;
    super(`${code}: ${message}`);
    this.status = status;
    this.code = payload?.error?.code ?? `HTTP_${status}`;
    this.field = payload?.error?.field ?? null;
    this.problems = payload?.error?.details?.problems ?? [];
    this.payload = payload;
  }
}

export function setCsrfToken(token) {
  state.csrfToken = token || "";
}

export function getCsrfToken() {
  return state.csrfToken;
}

async function request(method, path, body, options = {}) {
  const headers = { Accept: "application/json" };
  if (body !== undefined) {
    headers["Content-Type"] = "application/json";
  }
  if (method !== "GET" && method !== "HEAD" && state.csrfToken) {
    headers["X-WC-CSRF"] = state.csrfToken;
  }
  const controller = new AbortController();
  const timeoutMs = options.timeoutMs ?? 60000;
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  let response;
  try {
    response = await fetch(path, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: controller.signal,
    });
  } catch (error) {
    clearTimeout(timer);
    if (error?.name === "AbortError") {
      throw new ApiError(408, { error: { code: "E_TIMEOUT", message: `请求超时（${timeoutMs}ms）` } });
    }
    throw new ApiError(0, { error: { code: "E_NETWORK", message: "无法连接服务（它还在运行吗？）" } });
  }
  clearTimeout(timer);

  const text = await response.text();
  let payload = null;
  if (text) {
    try {
      payload = JSON.parse(text);
    } catch {
      payload = { error: { code: `HTTP_${response.status}`, message: text.slice(0, 200) } };
    }
  }
  if (!response.ok) {
    throw new ApiError(response.status, payload);
  }
  return payload;
}

export const api = {
  me: () => request("GET", "/api/auth/me"),
  health: () => request("GET", "/api/health"),
  version: () => request("GET", "/api/version"),

  listSessions: (archived = 0, limit = 100) =>
    request("GET", `/api/sessions?limit=${limit}&archived=${encodeURIComponent(String(archived))}`),
  createSession: (body) => request("POST", "/api/sessions", body ?? {}),
  getSession: (id) => request("GET", `/api/sessions/${encodeURIComponent(id)}`),
  renameSession: (id, title) => request("PATCH", `/api/sessions/${encodeURIComponent(id)}`, { title }),
  archiveSession: (id) => request("POST", `/api/sessions/${encodeURIComponent(id)}/archive`, {}),
  unarchiveSession: (id) => request("POST", `/api/sessions/${encodeURIComponent(id)}/unarchive`, {}),
  setSessionWorkspace: (id, workspaceId) =>
    request("PUT", `/api/sessions/${encodeURIComponent(id)}/workspace`, { workspace_id: workspaceId }),
  deleteSession: (id) => request("DELETE", `/api/sessions/${encodeURIComponent(id)}`),
  workspaces: () => request("GET", "/api/workspaces"),
  createWorkspace: (body) => request("POST", "/api/workspaces", body),
  updateWorkspace: (id, body) => request("PATCH", `/api/workspaces/${id}`, body),
  deleteWorkspace: (id) => request("DELETE", `/api/workspaces/${id}`),

  messages: (id, limit = 200) =>
    request("GET", `/api/sessions/${encodeURIComponent(id)}/messages?limit=${limit}`),
  postMessage: (id, content, attachments = []) =>
    request(
      "POST",
      `/api/sessions/${encodeURIComponent(id)}/messages`,
      { content, attachments },
      { timeoutMs: 120000 },
    ),
  regenerateReport: (id) =>
    request("POST", `/api/sessions/${encodeURIComponent(id)}/report`, {}),
  cancel: (id) => request("POST", `/api/sessions/${encodeURIComponent(id)}/cancel`, {}),
  steer: (id, content) => request("POST", `/api/sessions/${encodeURIComponent(id)}/steer`, { content }),
  followup: (id, content) => request("POST", `/api/sessions/${encodeURIComponent(id)}/followup`, { content }),
  channel: (id, params = {}) => {
    const query = new URLSearchParams();
    for (const [key, value] of Object.entries(params)) {
      if (value !== undefined && value !== null && value !== "") {
        query.set(key, String(value));
      }
    }
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("GET", `/api/sessions/${encodeURIComponent(id)}/channel${suffix}`);
  },

  listProfiles: () => request("GET", "/api/model-profiles"),
  createProfile: (body) => request("POST", "/api/model-profiles", body),
  updateProfile: (id, body) => request("PATCH", `/api/model-profiles/${id}`, body),
  deleteProfile: (id) => request("DELETE", `/api/model-profiles/${id}`),
  deleteProfileCascade: (id) => request("DELETE", `/api/model-profiles/${id}/cascade`),
  activateProfile: (id) => request("POST", `/api/model-profiles/${id}/activate`, {}),
  deactivateProfile: (id) => request("DELETE", `/api/model-profiles/${id}/activate`),
  board: (sessionId) => request("GET", `/api/sessions/${encodeURIComponent(sessionId)}/board`),
  createTask: (sessionId, body) =>
    request("POST", `/api/sessions/${encodeURIComponent(sessionId)}/tasks`, body),
  updateTask: (id, patch) => request("PATCH", `/api/tasks/${encodeURIComponent(id)}`, patch),
  deleteTask: (id) => request("DELETE", `/api/tasks/${encodeURIComponent(id)}`),
  createFinding: (sessionId, body) =>
    request("POST", `/api/sessions/${encodeURIComponent(sessionId)}/findings`, body),
  testProfile: (id) => request("POST", `/api/model-profiles/${id}/test`, {}, { timeoutMs: 120000 }),

  roles: () => request("GET", "/api/roles"),
  putRoles: (bindings) => request("PUT", "/api/roles", { bindings }),
  sessionPlan: (id) => request("GET", `/api/sessions/${encodeURIComponent(id)}/plan`),
  sessionExploration: (id) => request("GET", `/api/sessions/${encodeURIComponent(id)}/exploration`),
  assetGraph: (groupIds = []) => {
    const query = groupIds.length ? `?group_ids=${encodeURIComponent(groupIds.join(","))}` : "";
    return request("GET", `/api/asset-graph${query}`);
  },
  assets: (query = {}) => {
    const params = new URLSearchParams();
    if (query.kind) params.set("kind", query.kind);
    if (query.q) params.set("q", query.q);
    const suffix = params.toString() ? `?${params.toString()}` : "";
    return request("GET", `/api/assets${suffix}`);
  },
  createAsset: (body) => request("POST", "/api/assets", body),
  updateAsset: (id, body) => request("PATCH", `/api/assets/${encodeURIComponent(id)}`, body),
  deleteAsset: (id) => request("DELETE", `/api/assets/${encodeURIComponent(id)}`),
  addAssetFact: (id, body) =>
    request("POST", `/api/assets/${encodeURIComponent(id)}/facts`, body),
  deleteAssetFact: (id, factId) =>
    request(
      "DELETE",
      `/api/assets/${encodeURIComponent(id)}/facts/${encodeURIComponent(factId)}`,
    ),
  assetGroups: () => request("GET", "/api/asset-groups"),
  createAssetGroup: (body) => request("POST", "/api/asset-groups", body),
  updateAssetGroup: (id, body) =>
    request("PATCH", `/api/asset-groups/${encodeURIComponent(id)}`, body),
  deleteAssetGroup: (id) =>
    request("DELETE", `/api/asset-groups/${encodeURIComponent(id)}`),
  setAssetGroupMembers: (id, assetIds) =>
    request("PUT", `/api/asset-groups/${encodeURIComponent(id)}/members`, {
      asset_ids: assetIds,
    }),
  sessionAssetGroups: (id) =>
    request("GET", `/api/sessions/${encodeURIComponent(id)}/asset-groups`),
  setSessionAssetGroups: (id, groupIds) =>
    request("PUT", `/api/sessions/${encodeURIComponent(id)}/asset-groups`, {
      group_ids: groupIds,
    }),
  sessionEvidence: (id) => request("GET", `/api/sessions/${encodeURIComponent(id)}/evidence`),
  runReplay: (runId) => request("GET", `/api/runs/${encodeURIComponent(runId)}/replay`),
  exportSession: async (id) => {
    const response = await fetch(`/api/sessions/${encodeURIComponent(id)}/export`, {
      method: "POST",
      headers: { "X-WC-CSRF": state.csrfToken },
    });
    if (!response.ok) {
      let payload = null;
      try {
        payload = await response.json();
      } catch {
        payload = null;
      }
      throw new ApiError(response.status, payload);
    }
    return response.blob();
  },
  settings: () => request("GET", "/api/settings"),
  putSettings: (patch) => request("PUT", "/api/settings", { patch }),
  exportSettings: () => request("GET", "/api/settings/export"),
  importSettings: (settings, mode = "merge") =>
    request("POST", "/api/settings/import", { settings, mode }),
  resetSettings: (keys) =>
    request("POST", "/api/settings/reset", keys && keys.length ? { keys } : {}),
  settingsPresets: () => request("GET", "/api/settings/presets"),
  applyPreset: (id, dryRun = false) =>
    request("POST", `/api/settings/presets/${encodeURIComponent(id)}/apply`, { dry_run: dryRun }),
  setup: (body) => request("POST", "/api/setup", body),
  login: (body) => request("POST", "/api/auth/login", body),
  logout: () => request("POST", "/api/auth/logout", {}),
  approvals: (sessionId) =>
    request(
      "GET",
      `/api/approvals${sessionId ? `?session_id=${encodeURIComponent(sessionId)}` : ""}`,
    ),
  memory: (params = {}) => {
    const query = new URLSearchParams();
    for (const [key, value] of Object.entries(params)) {
      if (value) {
        query.set(key, String(value));
      }
    }
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("GET", `/api/memory${suffix}`);
  },
  rememberMemory: (body) => request("POST", "/api/memory", body),
  relateMemory: (body) => request("POST", "/api/memory/relate", body),
  memoryGraph: () => request("GET", "/api/memory/graph"),
  bulkMemory: (ids, action) => request("POST", "/api/memory/bulk", { ids, action }),
  memoryRecalls: (params = {}) => {
    const query = new URLSearchParams();
    for (const [key, value] of Object.entries(params)) {
      if (value !== undefined && value !== null && value !== "") {
        query.set(key, String(value));
      }
    }
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("GET", `/api/memory/recalls${suffix}`);
  },
  editMemory: (id, body) => request("PATCH", `/api/memory/${encodeURIComponent(id)}`, body),
  deleteMemory: (id) => request("DELETE", `/api/memory/${encodeURIComponent(id)}`),
  acceptMemory: (id) => request("POST", `/api/memory/${encodeURIComponent(id)}/accept`, {}),
  rejectMemory: (id) => request("POST", `/api/memory/${encodeURIComponent(id)}/reject`, {}),
  moveMemory: (id, scope) =>
    request("POST", `/api/memory/${encodeURIComponent(id)}/move`, { scope }),
  decideApproval: (id, decision, argsHash) =>
    request("POST", `/api/approvals/${encodeURIComponent(id)}/decide`, {
      decision,
      args_hash: argsHash,
    }),
  questions: (sessionId) =>
    request(
      "GET",
      `/api/questions${sessionId ? `?session_id=${encodeURIComponent(sessionId)}` : ""}`,
    ),
  answerQuestion: (id, answer) =>
    request("POST", `/api/questions/${encodeURIComponent(id)}/answer`, { answer }),
  trust: () => request("GET", "/api/trust"),
  putTrust: (dir, approve) => request("PUT", "/api/trust", { dir, approve }),
  skills: (params = {}) => {
    const query = new URLSearchParams();
    for (const [key, value] of Object.entries(params)) {
      if (value) {
        query.set(key, String(value));
      }
    }
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("GET", `/api/skills${suffix}`);
  },
  templates: (params = {}) => {
    const query = new URLSearchParams();
    for (const [key, value] of Object.entries(params)) {
      if (value) {
        query.set(key, String(value));
      }
    }
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("GET", `/api/prompt-templates${suffix}`);
  },
  saveSkill: (body) => request("POST", "/api/skills", body),
  saveTemplate: (body) => request("POST", "/api/prompt-templates", body),
  getSkill: (name, scope, cwd) => {
    const query = new URLSearchParams();
    if (scope) query.set("scope", scope);
    if (cwd) query.set("cwd", cwd);
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("GET", `/api/skills/${encodeURIComponent(name)}${suffix}`);
  },
  updateSkill: (name, body) =>
    request("PUT", `/api/skills/${encodeURIComponent(name)}`, body),
  setSkillEnabled: (name, enabled, scope, cwd) =>
    request("PUT", `/api/skills/${encodeURIComponent(name)}/enabled`, { enabled, scope, cwd }),
  getTemplate: (name, scope, cwd) => {
    const query = new URLSearchParams();
    if (scope) query.set("scope", scope);
    if (cwd) query.set("cwd", cwd);
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("GET", `/api/prompt-templates/${encodeURIComponent(name)}${suffix}`);
  },
  updateTemplate: (name, body) =>
    request("PUT", `/api/prompt-templates/${encodeURIComponent(name)}`, body),
  setTemplateEnabled: (name, enabled, scope, cwd) =>
    request("PUT", `/api/prompt-templates/${encodeURIComponent(name)}/enabled`, { enabled, scope, cwd }),
  deleteSkill: (name, scope, cwd) => {
    const query = new URLSearchParams();
    if (scope) {
      query.set("scope", scope);
    }
    if (cwd) {
      query.set("cwd", cwd);
    }
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("DELETE", `/api/skills/${encodeURIComponent(name)}${suffix}`);
  },
  deleteTemplate: (name, scope, cwd) => {
    const query = new URLSearchParams();
    if (scope) {
      query.set("scope", scope);
    }
    if (cwd) {
      query.set("cwd", cwd);
    }
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("DELETE", `/api/prompt-templates/${encodeURIComponent(name)}${suffix}`);
  },
  listAttachments: (sessionId) =>
    request("GET", `/api/sessions/${encodeURIComponent(sessionId)}/attachments`),
  uploadAttachment: async (sessionId, file) => {
    const response = await fetch(
      `/api/sessions/${encodeURIComponent(sessionId)}/attachments?name=${encodeURIComponent(file.name)}&mime=${encodeURIComponent(file.type || "application/octet-stream")}`,
      {
        method: "POST",
        headers: {
          "Content-Type": file.type || "application/octet-stream",
          "X-WC-CSRF": state.csrfToken,
        },
        body: file,
      },
    );
    const payload = await response.json().catch(() => null);
    if (!response.ok) {
      throw new ApiError(response.status, payload);
    }
    return payload;
  },
  logs: (tail = 200) => request("GET", `/api/logs?tail=${tail}`),
  channelSearch: (q, sessionId, limit = 100) => {
    const query = new URLSearchParams({ q, limit: String(limit) });
    if (sessionId) {
      query.set("session_id", sessionId);
    }
    return request("GET", `/api/channel/search?${query.toString()}`);
  },
  tools: (params = {}) => {
    const query = new URLSearchParams();
    for (const [key, value] of Object.entries(params)) {
      if (value) {
        query.set(key, String(value));
      }
    }
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("GET", `/api/tools${suffix}`);
  },
  cliTools: (cwd) =>
    request("GET", `/api/cli-tools${cwd ? `?cwd=${encodeURIComponent(cwd)}` : ""}`),
  saveCliTool: (body) => request("POST", "/api/cli-tools", body),
  deleteCliTool: (name, scope = "global", cwd) => {
    const query = new URLSearchParams({ scope });
    if (cwd) {
      query.set("cwd", cwd);
    }
    return request("DELETE", `/api/cli-tools/${encodeURIComponent(name)}?${query.toString()}`);
  },
  patchTool: (name, patch) =>
    request("PATCH", `/api/tools/${encodeURIComponent(name)}`, patch),
  fsList: (path) =>
    request(
      "GET",
      `/api/fs/list${path ? `?path=${encodeURIComponent(path)}` : ""}`,
    ),
  probeCliTool: (body) =>
    request("POST", "/api/cli-tools/probe", body, { timeoutMs: 90000 }),
  pickPath: (body) => request("POST", "/api/fs/pick", body),
  migrateDb: (path) => request("POST", "/api/db/migrate", { path }),
  createSubagent: (sessionId, body) =>
    request("POST", `/api/sessions/${encodeURIComponent(sessionId)}/subagents`, body),
  getSubagent: (id) => request("GET", `/api/subagents/${encodeURIComponent(id)}`),
  steerSubagent: (id, message) =>
    request("POST", `/api/subagents/${encodeURIComponent(id)}/steer`, { message }),
  cancelSubagent: (id) =>
    request("POST", `/api/subagents/${encodeURIComponent(id)}/cancel`, {}),
  subagentTraces: (sessionId, q) =>
    request(
      "GET",
      `/api/sessions/${encodeURIComponent(sessionId)}/subagents/traces?q=${encodeURIComponent(q)}`,
    ),
  updateSessionCwd: (id, cwd) =>
    request("PATCH", `/api/sessions/${encodeURIComponent(id)}`, { cwd }),
  compactSession: (sessionId) =>
    request("POST", `/api/sessions/${encodeURIComponent(sessionId)}/compact`, {}),
  mcpServers: (params = {}) => {
    const query = new URLSearchParams();
    for (const [key, value] of Object.entries(params)) {
      if (value !== undefined && value !== null && value !== "") {
        query.set(key, String(value));
      }
    }
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("GET", `/api/mcp-servers${suffix}`);
  },
  usage: (params = {}) => {
    const query = new URLSearchParams();
    for (const [key, value] of Object.entries(params)) {
      if (value) {
        query.set(key, String(value));
      }
    }
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("GET", `/api/usage${suffix}`);
  },
  notifyChannels: () => request("GET", "/api/notify/channels"),
  createNotifyChannel: (body) => request("POST", "/api/notify/channels", body),
  updateNotifyChannel: (id, patch) =>
    request("PATCH", `/api/notify/channels/${encodeURIComponent(id)}`, patch),
  deleteNotifyChannel: (id) =>
    request("DELETE", `/api/notify/channels/${encodeURIComponent(id)}`),
  testNotifyChannel: (id) =>
    request("POST", `/api/notify/channels/${encodeURIComponent(id)}/test`, {}),
  notifyDeliveries: (limit = 30) =>
    request("GET", `/api/notify/deliveries?limit=${limit}`),
  saveCustomTool: (body) => request("POST", "/api/custom-tools", body),
  updateFindingVerification: (id, body) =>
    request("PATCH", `/api/findings/${encodeURIComponent(id)}/verification`, body),
  verifyEvidenceWithModel: (id) =>
    request("POST", `/api/evidence/${encodeURIComponent(id)}/model-verify`, {}, { timeoutMs: 120000 }),
  reviewFindingWithModel: (id) =>
    request("POST", `/api/findings/${encodeURIComponent(id)}/model-review`, {}, { timeoutMs: 120000 }),
  approverStatus: () => request("GET", "/api/approvals/approver"),
  retestFinding: (id, body = {}) =>
    request("POST", `/api/findings/${encodeURIComponent(id)}/retest`, body),
  findingVerifications: (id) =>
    request("GET", `/api/findings/${encodeURIComponent(id)}/verifications`),
  approvalHistory: (params = {}) => {
    const query = new URLSearchParams();
    for (const [key, value] of Object.entries(params)) {
      if (value) query.set(key, String(value));
    }
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("GET", `/api/approvals/history${suffix}`);
  },
  sessionScope: (sessionId) =>
    request("GET", `/api/sessions/${encodeURIComponent(sessionId)}/scope`),
  putSessionScope: (sessionId, targets) =>
    request("PUT", `/api/sessions/${encodeURIComponent(sessionId)}/scope`, { targets }),
  deleteSessionScope: (sessionId) =>
    request("DELETE", `/api/sessions/${encodeURIComponent(sessionId)}/scope`),
  deleteCustomTool: (name, scope = "global", cwd) => {
    const query = new URLSearchParams({ scope });
    if (cwd) {
      query.set("cwd", cwd);
    }
    return request(
      "DELETE",
      `/api/custom-tools/${encodeURIComponent(name)}?${query.toString()}`,
    );
  },
  llmRecords: (params = {}) => {
    const query = new URLSearchParams();
    for (const [key, value] of Object.entries(params)) {
      if (value !== undefined && value !== null && value !== "") {
        query.set(key, String(value));
      }
    }
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("GET", `/api/llm-records${suffix}`);
  },
  llmRecord: (id) =>
    request("GET", `/api/llm-records/${encodeURIComponent(id)}`),
  clearLlmRecords: (sessionId) => {
    const query = new URLSearchParams();
    if (sessionId) {
      query.set("session_id", sessionId);
    }
    const suffix = query.toString() ? `?${query.toString()}` : "";
    return request("DELETE", `/api/llm-records${suffix}`);
  },
};
