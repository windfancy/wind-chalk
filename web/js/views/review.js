/* 审批工作台：独立的 finding 审核 / POE / 重测 / 历史页面（与数据共享看板分离）。 */

import { api } from "../api.js";

const VERIFICATION_LABELS = {
  unverified: "未验证",
  needs_retest: "待重测",
  verified: "已验证",
  false_positive: "误报",
};

const POE_LABELS = {
  poc: "POE·POC",
  exploit: "POE·Exploit",
  confirmed: "POE·已确认",
};

const KIND_LABELS = {
  insight: "发现",
  risk: "风险",
  decision: "决策",
  fact: "事实",
  verification: "验证结果",
  problem: "存在问题",
  document: "文档摘要",
  execution_error: "执行错误",
  result_summary: "结果概要",
};

function el(tag, cls, text) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  if (text !== undefined) node.textContent = text;
  return node;
}

function formatDateTime(value) {
  if (!value) return "";
  const d = new Date(value);
  return Number.isNaN(d.getTime()) ? value : d.toLocaleString("zh-CN", { hour12: false });
}

export function mountReview(root) {
  const view = { sessions: [], sessionId: "", findings: [], notice: "" };
  root.textContent = "";
  const container = el("div", "settings");
  root.append(container);

  const card = el("section", "card");
  card.append(el("h3", null, "审批工作台"));
  card.append(
    el(
      "p",
      "hint",
      "审批工作台：对「数据共享（只读看板）」里的条目做审核——设置验证状态 / POE 等级 / 证据，或发起重测。与看板分离，看板始终只读。",
    ),
  );

  const pickRow = el("div", "form-actions");
  const sessionSelect = document.createElement("select");
  const refreshBtn = el("button", null, "刷新");
  refreshBtn.type = "button";
  pickRow.append(sessionSelect, refreshBtn);
  card.append(pickRow);

  const notice = el("div", "hint");
  const list = el("div");
  card.append(notice, list);
  container.append(card);

  function setNotice(text, ok) {
    notice.textContent = text || "";
    notice.className = ok ? "hint ok" : "hint";
  }

  function renderList() {
    list.textContent = "";
    if (view.findings.length === 0) {
      list.append(el("div", "hint", "该会话还没有可审核的情报"));
      return;
    }
    for (const finding of view.findings) {
      const row = el("div", "rule-row");
      const main = el("div", "rule-main");
      const head = el("div", "rule-head");
      const status = finding.verification_status || "unverified";
      const poe = finding.poe_level || "poc";
      head.append(
        el("span", "badge", KIND_LABELS[finding.kind] ?? finding.kind),
        el("span", `badge ${status === "verified" ? "ok" : status === "false_positive" ? "running" : ""}`, VERIFICATION_LABELS[status] ?? status),
        el("span", "tag", POE_LABELS[poe] ?? poe),
        el("span", "tag", finding.id),
        el("span", "time", formatDateTime(finding.created_at)),
      );
      main.append(head);
      main.append(el("div", "rule-detail", finding.content));
      const meta = [];
      if (finding.task_id) meta.push(`关联任务：${finding.task_id}`);
      if (finding.verified_by) meta.push(`验证人：${finding.verified_by}`);
      if (finding.verification_note) meta.push(`备注：${finding.verification_note}`);
      if ((finding.evidence_ids ?? []).length > 0) meta.push(`证据：${finding.evidence_ids.join("、")}`);
      if (meta.length > 0) main.append(el("div", "hint", meta.join(" · ")));

      const actions = el("div", "form-actions");
      const editBtn = el("button", null, "审核 / POE");
      editBtn.type = "button";
      const retestBtn = el("button", null, "发起重测");
      retestBtn.type = "button";
      const historyBtn = el("button", null, "历史");
      historyBtn.type = "button";
      actions.append(editBtn, retestBtn, historyBtn);
      main.append(actions);

      const form = el("div", "form-grid");
      form.hidden = true;
      const statusSelect = document.createElement("select");
      for (const [value, label] of Object.entries(VERIFICATION_LABELS)) {
        const option = document.createElement("option");
        option.value = value;
        option.textContent = label;
        statusSelect.append(option);
      }
      statusSelect.value = status;
      const poeSelect = document.createElement("select");
      for (const [value, label] of Object.entries(POE_LABELS)) {
        const option = document.createElement("option");
        option.value = value;
        option.textContent = label;
        poeSelect.append(option);
      }
      poeSelect.value = poe;
      const noteInput = document.createElement("input");
      noteInput.type = "text";
      noteInput.placeholder = "验证说明 / 误报原因（verified 需要说明或证据）";
      noteInput.value = finding.verification_note || "";
      const evidenceInput = document.createElement("input");
      evidenceInput.type = "text";
      evidenceInput.placeholder = "证据 id（逗号分隔，可选）";
      evidenceInput.value = (finding.evidence_ids ?? []).join(", ");
      const saveBtn = el("button", "primary", "保存审核结果");
      saveBtn.type = "button";
      const formActions = el("div", "form-actions");
      formActions.append(saveBtn);
      form.append(
        labeled("验证状态", statusSelect),
        labeled("POE 等级", poeSelect),
        labeled("说明", noteInput),
        labeled("证据 id", evidenceInput),
        formActions,
      );
      const historyBox = el("div", "hint");
      historyBox.hidden = true;
      main.append(form, historyBox);

      editBtn.addEventListener("click", () => {
        form.hidden = !form.hidden;
      });
      saveBtn.addEventListener("click", async () => {
        try {
          await api.updateFindingVerification(finding.id, {
            status: statusSelect.value,
            poe_level: poeSelect.value,
            note: noteInput.value,
            evidence_ids: evidenceInput.value.split(",").map((x) => x.trim()).filter(Boolean),
          });
          setNotice("审核结果已保存", true);
          await loadFindings();
        } catch (error) {
          setNotice(describeError(error), false);
        }
      });
      retestBtn.addEventListener("click", async () => {
        try {
          const payload = await api.retestFinding(finding.id, {
            instruction: noteInput.value.trim() || undefined,
          });
          setNotice(`已创建重测任务 ${payload.task?.id ?? ""}`, true);
          await loadFindings();
        } catch (error) {
          setNotice(describeError(error), false);
        }
      });
      historyBtn.addEventListener("click", async () => {
        if (!historyBox.hidden) {
          historyBox.hidden = true;
          return;
        }
        try {
          const payload = await api.findingVerifications(finding.id);
          const rows = (payload.verifications ?? []).map(
            (item) =>
              `${formatDateTime(item.created_at)} · ${item.action} · ${item.from_status || "-"}→${item.to_status}${item.poe_level ? ` · ${item.poe_level}` : ""}${item.note ? ` · ${item.note}` : ""}`,
          );
          historyBox.textContent = rows.length > 0 ? rows.join("\n") : "（暂无验证历史）";
          historyBox.style.whiteSpace = "pre-wrap";
          historyBox.hidden = false;
        } catch (error) {
          setNotice(describeError(error), false);
        }
      });
      row.append(main);
      list.append(row);
    }
  }

  function labeled(caption, input) {
    const label = el("label", "field");
    label.append(el("span", null, caption), input);
    return label;
  }

  function describeError(error) {
    return error?.message || String(error);
  }

  async function loadFindings() {
    if (!view.sessionId) {
      view.findings = [];
      renderList();
      return;
    }
    try {
      const board = await api.board(view.sessionId);
      view.findings = board.findings ?? [];
      renderList();
    } catch (error) {
      setNotice(describeError(error), false);
    }
  }

  async function loadSessions() {
    try {
      const payload = await api.listSessions();
      view.sessions = payload.sessions ?? payload ?? [];
      sessionSelect.textContent = "";
      const placeholder = document.createElement("option");
      placeholder.value = "";
      placeholder.textContent = "选择会话（查看其情报）";
      sessionSelect.append(placeholder);
      for (const session of view.sessions) {
        const option = document.createElement("option");
        option.value = session.id;
        option.textContent = session.title || session.id;
        sessionSelect.append(option);
      }
      if (view.sessions.length > 0) {
        sessionSelect.value = view.sessionId || view.sessions[0].id;
        view.sessionId = sessionSelect.value;
        await loadFindings();
      }
    } catch (error) {
      setNotice(describeError(error), false);
    }
  }

  sessionSelect.addEventListener("change", () => {
    view.sessionId = sessionSelect.value;
    loadFindings();
  });
  refreshBtn.addEventListener("click", () => {
    loadSessions();
  });

  loadSessions();
  return () => {};
}
