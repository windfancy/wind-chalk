/* 管理器与预算页：上下文压缩管理器、预算/限额、记忆管理器、评估与规划管理器、输出处理 + 手动压缩。 */

import { api } from "../api.js";
import { renderSettingsSections } from "./settings_form.js";
import { describeError, el, preparePage, showNotice } from "./ui.js";

export function mountManagers(root) {
  const container = preparePage(
    root,
    "管理器与预算",
    "各管理器（plan / execution / eval 三个上下文管理器共用同一压缩阈值）与运行级预算、循环/记忆/提示资源开关。",
  );

  renderSettingsSections(container, [
    {
      title: "上下文管理器（统一压缩阈值）",
      hint:
        "压缩阈值是单一口径：plan / execution / eval 三个管理器各自用「自己的模型窗口 × percent」算阈值，改这一处三边同时生效。",
      prefixes: ["context.compaction."],
    },
    {
      title: "预算与限额",
      hint: "轮次/token 预算耗尽 → 收尾并终态 budget_exhausted；墙钟超时同理；question_timeout 到点返回「用户未回答」。",
      prefixes: ["limits."],
    },
    {
      title: "记忆管理器",
      hint: "L1 会话摘要 / L2 日摘要 / L3 长期记忆（候选制）；召回注入有 token 预算，并被压缩阈值整除封顶。",
      prefixes: ["memory."],
    },
    {
      title: "工具输出处理（digest / 内联上限）",
      hint: "大输出可先由本地小模型压要点；超过内联上限的输出会截断进 transcript 并强制写证据。",
      prefixes: ["tools.digest", "tools.inline_output_bytes"],
    },
    {
      title: "规划与验收管理器",
      hint: "planning.enabled 且 planner 角色可用才生成计划；goal 未达成时按 planning.max_loops 做增量重规划（0=关闭），planning.goal_eval_enabled 控制是否调用 judge 做 goal 级评估；judge.send_evidence_body 控制是否把证据正文交给 judge。",
      prefixes: ["planning.", "judge.", "executor."],
    },
    {
      title: "提示资源开关",
      prefixes: ["prompts."],
    },
  ]);

  // ---------------- 手动压缩 ----------------
  const card = el("section", "card");
  card.append(el("h3", null, "手动触发压缩"));
  card.append(
    el(
      "p",
      "hint",
      "对某个会话最近消息强制跑一次上下文压缩（调试图标）；需已绑定 compactor 角色。不修改已落库消息，结果会记入压缩历史与用量。",
    ),
  );
  const row = el("div", "form-actions");
  const input = document.createElement("input");
  input.type = "text";
  input.placeholder = "会话 id（如 s_…）";
  const button = el("button", "primary", "压缩一次");
  row.append(input, button);
  const notice = el("div");
  const output = el("pre");
  output.hidden = true;
  card.append(row, notice, output);
  container.append(card);

  button.addEventListener("click", async () => {
    const sessionId = input.value.trim();
    if (!sessionId) {
      showNotice(notice, "bad", "请填会话 id");
      return;
    }
    showNotice(notice, "", "");
    try {
      const payload = await api.compactSession(sessionId);
      output.hidden = false;
      output.textContent = JSON.stringify(payload, null, 2);
      showNotice(notice, "ok", `压缩完成：${payload.status}（tokens ${payload.tokens_before} → ${payload.tokens_after}）`);
    } catch (error) {
      output.hidden = true;
      showNotice(notice, "bad", describeError(error));
    }
  });

  return () => {};
}
