/* 通知渠道页：webhook / 飞书 / 钉钉推送 + 事件订阅 + 测试发送 + 投递记录。 */

import { api } from "../api.js";
import { describeError, el, formatDateTime, preparePage, showNotice } from "./ui.js";

const KIND_OPTIONS = [
  ["webhook", "通用 Webhook（POST JSON）"],
  ["feishu", "飞书机器人"],
  ["dingtalk", "钉钉机器人"],
];

const EVENT_LABELS = {
  "run.completed": "运行完成",
  "run.failed": "运行失败",
  "run.cancelled": "运行已取消",
  "run.paused": "运行已暂停",
  "run.budget_exhausted": "运行预算耗尽",
  "subagent.finished": "子代理结束",
  "approval.pending": "待审批",
  "question.pending": "待回答",
};

export function mountNotify(root) {
  const container = preparePage(
    root,
    "通知渠道",
    "运行结束/失败/暂停/预算耗尽、子代理结束、待审批、待回答时推送到 webhook、飞书或钉钉。默认拦截指向私网/环回地址的 URL（需在「设置 → 通知」开启 notify.allow_private_urls 才允许本地推送）；密钥加密存储、API 不回显明文。",
  );

  // ---------------- 新增渠道 ----------------
  const formCard = el("section", "card");
  formCard.append(el("h3", null, "添加通知渠道"));
  const fieldOf = (caption, input, wide = false) => {
    const label = el("label", `field${wide ? " wide" : ""}`);
    label.append(el("span", null, caption), input);
    return label;
  };
  const form = el("form", "form-grid");
  const nameInput = document.createElement("input");
  nameInput.type = "text";
  nameInput.placeholder = "渠道名称（如 飞书-运维群）";
  const kindSelect = document.createElement("select");
  for (const [value, label] of KIND_OPTIONS) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = label;
    kindSelect.append(option);
  }
  const urlInput = document.createElement("input");
  urlInput.type = "url";
  urlInput.placeholder = "https://...（webhook / 机器人地址）";
  const secretInput = document.createElement("input");
  secretInput.type = "password";
  secretInput.autocomplete = "new-password";
  secretInput.placeholder = "可选：webhook 用于 HMAC-SHA256 签名（x-wc-signature），加密存储不回显";
  const eventsWrap = el("div", "composer-actions");
  const eventBoxes = [];
  for (const [event, label] of Object.entries(EVENT_LABELS)) {
    const labelEl = document.createElement("label");
    labelEl.style.display = "inline-flex";
    labelEl.style.gap = "4px";
    labelEl.style.alignItems = "center";
    const box = document.createElement("input");
    box.type = "checkbox";
    box.value = event;
    eventBoxes.push(box);
    labelEl.append(box, el("span", null, label));
    eventsWrap.append(labelEl);
  }
  const eventHint = el("span", "hint", "不勾选 = 订阅全部事件");
  const eventsField = el("div", "field wide");
  eventsField.append(el("span", null, "订阅事件"), eventsWrap, eventHint);
  const saveButton = el("button", "primary", "添加渠道");
  saveButton.type = "submit";
  const actions = el("div", "form-actions");
  actions.append(saveButton);
  form.append(
    fieldOf("名称", nameInput),
    fieldOf("类型", kindSelect),
    fieldOf("URL", urlInput, true),
    fieldOf("密钥（仅 webhook 使用）", secretInput),
    eventsField,
    actions,
  );
  const formNotice = el("div");
  formCard.append(form, formNotice);

  // ---------------- 渠道列表 ----------------
  const listCard = el("section", "card");
  listCard.append(el("h3", null, "已配置渠道"));
  const listBox = el("div");
  listCard.append(listBox);

  // ---------------- 投递记录 ----------------
  const deliveryCard = el("section", "card");
  const deliveryHead = el("div", "composer-actions");
  deliveryHead.append(el("h3", null, "最近投递记录"));
  const refreshButton = el("button", null, "刷新");
  refreshButton.type = "button";
  deliveryHead.append(refreshButton);
  const deliveryBox = el("div");
  deliveryCard.append(deliveryHead, deliveryBox);

  container.append(formCard, listCard, deliveryCard);

  function parseEvents(channel) {
    if (Array.isArray(channel.events)) return channel.events;
    try {
      return JSON.parse(channel.events || "[]");
    } catch {
      return [];
    }
  }

  function renderChannels(channels) {
    listBox.textContent = "";
    if (channels.length === 0) {
      listBox.append(el("div", "empty", "还没有通知渠道：在上面的表单添加一个。"));
      return;
    }
    for (const channel of channels) {
      const row = el("div", "profile-row");
      const events = parseEvents(channel);
      const eventText = events.length === 0 ? "全部事件" : events.map((e) => EVENT_LABELS[e] || e).join("、");
      const desc = el("div");
      desc.style.flex = "1";
      desc.append(
        el("div", null, `${channel.name}（${channel.kind}）${channel.enabled ? "" : " · 已停用"}`),
        el("div", "hint", `${channel.url} · ${eventText}${channel.has_secret ? " · 已设密钥" : ""}`),
      );
      const toggle = el("button", null, channel.enabled ? "停用" : "启用");
      toggle.type = "button";
      toggle.addEventListener("click", async () => {
        try {
          await api.updateNotifyChannel(channel.id, { enabled: !channel.enabled });
          await load();
        } catch (error) {
          showNotice(formNotice, "bad", describeError(error));
        }
      });
      const test = el("button", null, "测试发送");
      test.type = "button";
      test.addEventListener("click", async () => {
        test.disabled = true;
        try {
          const result = await api.testNotifyChannel(channel.id);
          if (result.ok) {
            showNotice(formNotice, "ok", `已向「${channel.name}」发送测试通知。`);
          } else {
            showNotice(formNotice, "bad", `测试失败：${result.error || `HTTP ${result.status_code}`}`);
          }
          await loadDeliveries();
        } catch (error) {
          showNotice(formNotice, "bad", describeError(error));
        } finally {
          test.disabled = false;
        }
      });
      const remove = el("button", null, "删除");
      remove.type = "button";
      remove.addEventListener("click", async () => {
        if (!window.confirm(`确认删除通知渠道「${channel.name}」？`)) return;
        try {
          await api.deleteNotifyChannel(channel.id);
          await load();
        } catch (error) {
          showNotice(formNotice, "bad", describeError(error));
        }
      });
      row.append(desc, toggle, test, remove);
      listBox.append(row);
    }
  }

  function renderDeliveries(deliveries) {
    deliveryBox.textContent = "";
    if (deliveries.length === 0) {
      deliveryBox.append(el("div", "empty", "还没有投递记录。"));
      return;
    }
    for (const item of deliveries) {
      const row = el("div", "profile-row");
      row.append(
        el("span", "name", formatDateTime(item.created_at)),
        el("span", "tag", item.channel_name || item.channel_id || "-"),
        el("span", "tag", EVENT_LABELS[item.event] || item.event),
        el("span", "tag", item.ok ? "成功" : `失败${item.status_code ? ` HTTP ${item.status_code}` : ""}`),
      );
      if (item.error) {
        row.title = item.error;
      }
      deliveryBox.append(row);
    }
  }

  async function loadDeliveries() {
    try {
      const payload = await api.notifyDeliveries(30);
      renderDeliveries(payload.deliveries ?? []);
    } catch (error) {
      showNotice(formNotice, "bad", describeError(error));
    }
  }

  async function load() {
    try {
      const payload = await api.notifyChannels();
      renderChannels(payload.channels ?? []);
      await loadDeliveries();
    } catch (error) {
      showNotice(formNotice, "bad", describeError(error));
    }
  }

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const events = eventBoxes.filter((box) => box.checked).map((box) => box.value);
    try {
      await api.createNotifyChannel({
        name: nameInput.value.trim(),
        kind: kindSelect.value,
        url: urlInput.value.trim(),
        secret: secretInput.value.trim() || undefined,
        events,
        enabled: true,
      });
      nameInput.value = "";
      urlInput.value = "";
      secretInput.value = "";
      for (const box of eventBoxes) box.checked = false;
      showNotice(formNotice, "ok", "已添加通知渠道。");
      await load();
    } catch (error) {
      showNotice(formNotice, "bad", describeError(error));
    }
  });
  refreshButton.addEventListener("click", () => loadDeliveries());

  load();
  return () => {};
}
