/* 角色配置页（§4.2 / §4.8）：每个角色选 profile、覆盖参数、降级链；显示解析出的调用链。 */

import { api } from "../api.js";

const ROLE_LABELS = {
  executor: "执行（executor）",
  planner: "规划（planner）",
  compactor: "压缩（compactor）",
  memory: "记忆（memory）",
  judge: "验收（judge）",
  digest: "输出预消化（digest）",
  worker: "子执行器（worker，M8 可选）",
};

const THINKING_VALUES = ["", "low", "medium", "high"];

export function mountRoles(root) {
  const view = { roles: [], bindings: new Map(), chains: [], profiles: [], active: null, notice: null };

  root.textContent = "";
  const container = document.createElement("div");
  container.className = "settings";

  const intro = document.createElement("section");
  intro.className = "card";
  const introTitle = document.createElement("h3");
  introTitle.textContent = "角色与降级链";
  const introText = document.createElement("p");
  introText.textContent =
    "每个角色可以绑定一个模型 Profile（留空 = 跟随 executor / 当前激活 Profile）。fallbacks 用逗号分隔，最多 4 跳；没绑定的角色会自动回退到 executor。";
  intro.append(introTitle, introText);

  const tableCard = document.createElement("section");
  tableCard.className = "card";
  const rowsBox = document.createElement("div");
  const actions = document.createElement("div");
  actions.className = "form-actions";
  const saveButton = document.createElement("button");
  saveButton.className = "primary";
  saveButton.textContent = "保存绑定";
  const notice = document.createElement("div");
  actions.append(saveButton);
  tableCard.append(rowsBox, actions, notice);

  const chainCard = document.createElement("section");
  chainCard.className = "card";
  const chainTitle = document.createElement("h3");
  chainTitle.textContent = "解析出的调用链（保存后刷新）";
  const chainBox = document.createElement("div");
  chainCard.append(chainTitle, chainBox);

  container.append(intro, tableCard, chainCard);
  root.append(container);

  function profileOptions(select, selected) {
    const none = document.createElement("option");
    none.value = "";
    none.textContent = "（不绑定，跟随 executor）";
    select.append(none);
    for (const profile of view.profiles) {
      const option = document.createElement("option");
      option.value = profile.name;
      option.textContent = `${profile.name} · ${profile.model}${profile.is_local ? " · 本地" : ""}${profile.enabled ? "" : "（停用）"}`;
      select.append(option);
    }
    select.value = selected ?? "";
  }

  function renderRows() {
    rowsBox.textContent = "";
    for (const role of view.roles) {
      const binding = view.bindings.get(role) ?? { role, profile: "", fallbacks: [], temperature: null, max_output: null, thinking: null };
      const row = document.createElement("div");
      row.className = "profile-row";
      row.classList.add("role-row");

      const label = document.createElement("span");
      label.className = "name";
      label.textContent = ROLE_LABELS[role] ?? role;

      const profileSelect = document.createElement("select");
      profileOptions(profileSelect, binding.profile);

      const temperature = document.createElement("input");
      temperature.type = "number";
      temperature.step = "0.1";
      temperature.placeholder = "temp";
      temperature.title = "temperature 覆盖";
      temperature.value = binding.temperature ?? "";

      const maxOutput = document.createElement("input");
      maxOutput.type = "number";
      maxOutput.placeholder = "max_output";
      maxOutput.title = "max_output 覆盖";
      maxOutput.value = binding.max_output ?? "";

      const thinking = document.createElement("select");
      thinking.title = "thinking 覆盖";
      for (const value of THINKING_VALUES) {
        const option = document.createElement("option");
        option.value = value;
        option.textContent = value === "" ? "thinking 默认" : value;
        thinking.append(option);
      }
      thinking.value = binding.thinking ?? "";

      const fallbacks = document.createElement("input");
      fallbacks.type = "text";
      fallbacks.placeholder = "fallbacks（逗号分隔）";
      fallbacks.title = "降级链（profile 名，逗号分隔）";
      fallbacks.value = (binding.fallbacks ?? []).join(",");

      row.append(label, profileSelect, temperature, maxOutput, thinking, fallbacks);
      rowsBox.append(row);

      const collect = () => {
        view.bindings.set(role, {
          role,
          profile: profileSelect.value,
          temperature: temperature.value === "" ? null : Number(temperature.value),
          max_output: maxOutput.value === "" ? null : Number(maxOutput.value),
          thinking: thinking.value === "" ? null : thinking.value,
          fallbacks: fallbacks.value
            .split(",")
            .map((name) => name.trim())
            .filter(Boolean),
        });
      };
      for (const node of [profileSelect, temperature, maxOutput, thinking, fallbacks]) {
        node.addEventListener("change", collect);
      }
      collect();
    }
  }

  function renderChains() {
    chainBox.textContent = "";
    for (const chain of view.chains) {
      const row = document.createElement("div");
      row.className = "profile-row";
      const name = document.createElement("span");
      name.className = "name";
      name.textContent = chain.role;
      const detail = document.createElement("span");
      detail.className = "tag";
      const parts = [];
      if (chain.chain?.length) {
        parts.push(chain.chain.join(" → "));
      } else {
        parts.push("（无可用的 profile）");
      }
      if (chain.truncated) {
        parts.push("已截断到 4 跳");
      }
      if (chain.missing?.length) {
        parts.push(`缺失/停用：${chain.missing.join(", ")}`);
      }
      detail.textContent = parts.join(" · ");
      row.append(name, detail);
      chainBox.append(row);
    }
  }

  function renderNotice() {
    notice.textContent = "";
    if (!view.notice) {
      return;
    }
    const node = document.createElement("div");
    node.className = `notice ${view.notice.kind}`;
    node.textContent = view.notice.text;
    notice.append(node);
  }

  async function reload() {
    const payload = await api.roles();
    view.roles = payload.roles ?? [];
    view.profiles = payload.profiles ?? [];
    view.active = payload.active ?? null;
    view.chains = payload.chains ?? [];
    view.bindings = new Map();
    for (const binding of payload.bindings ?? []) {
      view.bindings.set(binding.role, binding);
    }
    renderRows();
    renderChains();
    renderNotice();
  }

  saveButton.addEventListener("click", async () => {
    // 收集当前表单里的所有角色（包含未改动的）
    const bindings = view.roles.map((role) => view.bindings.get(role)).filter(Boolean);
    try {
      await api.putRoles(bindings.filter((binding) => binding.profile !== "" || binding.fallbacks.length > 0));
      view.notice = { kind: "ok", text: "已保存角色绑定" };
      await reload();
    } catch (error) {
      const problems = error.problems ?? [];
      view.notice = {
        kind: "bad",
        text:
          problems.length > 0
            ? `校验失败：${problems.map((problem) => `${problem.field}: ${problem.message}`).join("；")}`
            : error.message,
      };
      renderNotice();
    }
  });

  reload().catch((error) => {
    view.notice = { kind: "bad", text: error.message };
    renderNotice();
  });

  return () => {};
}
