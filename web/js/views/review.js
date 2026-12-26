/* 审批工作台：独立的 finding 审核 / POE / 重测 / 历史页面（与数据共享看板分离）。 */

import { api } from "../api.js";

const VERIFICATION_LABELS = {
  unverified: "未验证",
  needs_retest: "待重测",
  verified: "已验证",
  false_positive: "误报",
};

const CONCLUSION_LABELS = {
  supports: "证据支持",
  contradicts: "证据矛盾",
  insufficient: "证据不足",
};

const FIX_STATUS_LABELS = {
  unknown: "修复状态未知",
  open: "待修复",
  fixed: "已修复",
  not_applicable: "不适用",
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

  const approverLine = el("div", "hint");
  const notice = el("div", "hint");
  const list = el("div");
  card.append(approverLine, notice, list);
  container.append(card);

  // 审批记录（含模型自动审批 decided_by=model 与结构化 details）
  const historyCard = el("section", "card");
  historyCard.append(el("h3", null, "审批记录（含模型自动审批）"));
  const historyList = el("div");
  historyCard.append(historyList);
  container.append(historyCard);

  async function loadHistory() {
    historyList.textContent = "";
    if (!view.sessionId) {
      historyList.append(el("div", "hint", "请选择会话"));
      return;
    }
    try {
      const payload = await api.approvalHistory({ session_id: view.sessionId, limit: 50 });
      const decisions = payload.decisions ?? [];
      if (decisions.length === 0) {
        historyList.append(el("div", "hint", "该会话还没有审批记录"));
        return;
      }
      for (const item of decisions) {
        let details = null;
        if (item.details_json) {
          try {
            details = JSON.parse(item.details_json);
          } catch {
            details = null;
          }
        }
        const row = el("div", "rule-row");
        const main = el("div", "rule-main");
        const head = el("div", "rule-head");
        const byLabel = {
          human: "人工",
          model: "模型（approver）",
          turbo: "Turbo 放行",
          rule: "硬拒规则",
          system: "系统",
          timeout: "超时",
        }[item.decided_by] ?? item.decided_by;
        head.append(
          el("span", "badge", item.tool_name),
          el("span", `badge ${item.decision === "deny" ? "running" : "ok"}`, item.decision),
          el("span", "tag", byLabel),
          el("span", "time", formatDateTime(item.created_at)),
        );
        main.append(head);
        const parts = [];
        if (item.risk) parts.push(`风险 ${item.risk}`);
        if (item.rule_hit) parts.push(`规则 ${item.rule_hit}`);
        if (item.reason) parts.push(item.reason);
        if (details?.confidence != null) parts.push(`置信 ${Number(details.confidence).toFixed(2)}`);
        if (details?.evidence_refs?.length) parts.push(`引用证据 ${details.evidence_refs.join("、")}`);
        if (parts.length) main.append(el("div", "hint", parts.join(" · ")));
        row.append(main);
        historyList.append(row);
      }
    } catch (error) {
      historyList.append(el("div", "hint", `读取审批记录失败：${describeError(error)}`));
    }
  }

  // approver 角色与模型自动审批配置摘要
  api
    .approverStatus()
    .then((status) => {
      const bound = status.approver_bound ? "已绑定 approver 模型" : "未绑定 approver（自动审批不会生效）";
      const auto = status.auto_enabled
        ? `模型自动审批：开启（最高风险 ${status.auto_max_risk}，超时 ${status.timeout_seconds}s，仅高置信自动放行；拒绝/低置信回落人工）`
        : "模型自动审批：关闭（全部人工）";
      const findingAuto = status.finding_enabled
        ? "finding 自动审核：开启（创建后自动触发；仅「证据支持」且引用证据有效时标 verified，其余写中文备注待人工）"
        : "finding 自动审核：关闭";
      approverLine.textContent = `${bound} · ${auto} · ${findingAuto} · 证据核验建议：${status.evidence_enabled ? "开启（手动触发）" : "关闭"}`;
    })
    .catch(() => {
      approverLine.textContent = "";
    });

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
        el("span", "tag", FIX_STATUS_LABELS[finding.fix_status ?? "unknown"] ?? (finding.fix_status ?? "修复状态未知")),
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
      const modelVerdict = finding.model_verdict;
      if (modelVerdict?.conclusion) {
        const confidence = modelVerdict.confidence == null ? "" : `（置信 ${Number(modelVerdict.confidence).toFixed(2)}）`;
        const conclusion = CONCLUSION_LABELS[modelVerdict.conclusion] ?? modelVerdict.conclusion;
        main.append(
          el(
            "div",
            "hint",
            `模型审核：${conclusion}${confidence}${modelVerdict.reason ? ` · ${modelVerdict.reason}` : ""}${modelVerdict.evidence_refs?.length ? ` · 引用证据 ${modelVerdict.evidence_refs.join("、")}` : ""}`,
          ),
        );
      }
      // 证据 ID / SHA256 / 物理路径 / 原文入口 / 模型核验按钮（0.3.4）
      const evidenceDetails = Array.isArray(finding.evidence) ? finding.evidence : [];
      for (const evidence of evidenceDetails) {
        const evRow = el("div", "composer-actions");
        const evText = el(
          "span",
          "evidence-detail",
          evidence.missing
            ? `证据 ${evidence.id}（详情缺失）`
            : `证据 ${evidence.id} · sha256 ${evidence.sha256} · ${evidence.physical_path}`,
        );
        evRow.append(evText);
        if (!evidence.missing) {
          const raw = el("a", "evidence-chip", "查看原文");
          raw.href = evidence.raw_url;
          raw.target = "_blank";
          raw.rel = "noopener";
          evRow.append(raw);
        }
        const verifyBtn = el("button", null, "模型核验证据");
        verifyBtn.type = "button";
        verifyBtn.title = "让 approver 角色核验该证据真实性（仅给出建议并写审计）";
        verifyBtn.addEventListener("click", async () => {
          try {
            const payload = await api.verifyEvidenceWithModel(evidence.id);
            const verdict = payload.verdict ?? {};
            setNotice(
              `证据 ${evidence.id} 核验建议：${verdict.decision ?? "?"}（置信 ${Number(verdict.confidence ?? 0).toFixed(2)}）${verdict.reason ? ` · ${verdict.reason}` : ""}`,
              verdict.decision === "accept",
            );
          } catch (error) {
            setNotice(describeError(error), false);
          }
        });
        evRow.append(verifyBtn);
        main.append(evRow);
      }
      if (evidenceDetails.length === 0 && (finding.evidence_ids ?? []).length > 0) {
        const missingIds = (finding.evidence_ids ?? []).join("、");
        main.append(el("div", "hint", `证据详情未返回（${missingIds}）；可在数据共享看板或证据接口查看`));
      }

      const actions = el("div", "form-actions");
      const verifyBtn = el("button", "primary", "标为已验证");
      verifyBtn.type = "button";
      verifyBtn.addEventListener("click", async () => {
        try {
          await api.updateFindingVerification(finding.id, {
            status: "verified",
            poe_level: poe,
            note: finding.verification_note || "人工核验通过",
          });
          setNotice("已标为已验证", true);
          await loadFindings();
        } catch (error) {
          setNotice(describeError(error), false);
        }
      });
      const falsePositiveBtn = el("button", null, "标为误报");
      falsePositiveBtn.type = "button";
      falsePositiveBtn.addEventListener("click", async () => {
        const reason = window.prompt("误报原因（必填）", finding.verification_note || modelVerdict?.reason || "");
        if (reason == null) return;
        try {
          await api.updateFindingVerification(finding.id, {
            status: "false_positive",
            poe_level: poe,
            note: reason,
          });
          setNotice("已标为误报", true);
          await loadFindings();
        } catch (error) {
          setNotice(describeError(error), false);
        }
      });
      const editBtn = el("button", null, "审核 / POE");
      editBtn.type = "button";
      const retestBtn = el("button", null, "发起重测");
      retestBtn.type = "button";
      const historyBtn = el("button", null, "历史");
      historyBtn.type = "button";
      const modelBtn = el("button", null, "模型审核建议");
      modelBtn.type = "button";
      modelBtn.title = "立即用 approver 模型审核该 finding（仅证据支持且引用有效才自动 verified，其余写备注待人工）";
      actions.append(verifyBtn, falsePositiveBtn, editBtn, retestBtn, historyBtn, modelBtn);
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
      modelBtn.addEventListener("click", async () => {
        try {
          setNotice("正在请求 approver 模型审核…", true);
          const payload = await api.reviewFindingWithModel(finding.id);
          const assessment = payload.assessment ?? {};
          const conclusion = CONCLUSION_LABELS[assessment.conclusion] ?? assessment.conclusion ?? "?";
          const appliedText = payload.applied
            ? ` · 已写入审核状态/备注（${payload.review?.verification_status ?? ""}）`
            : " · 已人工定性，仅记录建议";
          setNotice(
            `模型审核：${conclusion}（置信 ${Number(assessment.confidence ?? 0).toFixed(2)}）${assessment.reason ? ` · ${assessment.reason}` : ""}${assessment.evidence_refs?.length ? ` · 引用证据 ${assessment.evidence_refs.join("、")}` : ""}${appliedText}`,
            assessment.conclusion === "supports",
          );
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
      await loadHistory();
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
