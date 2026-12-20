/* SSE 封装：持久帧（带 id = seq）+ 瞬时增量帧（execution.delta），断线按 after=seq 续传。 */

export class SessionStream {
  constructor(sessionId, handlers) {
    this.sessionId = sessionId;
    this.handlers = handlers;
    this.lastSeq = 0;
    this.source = null;
    this.closed = false;
    this.retryDelay = 1000;
    this.reconnectTimer = null;
    this.onStateChange = handlers.onStateChange ?? (() => {});
  }

  start(afterSeq = 0) {
    this.lastSeq = afterSeq;
    this.closed = false;
    this.connect();
  }

  connect() {
    if (this.closed) {
      return;
    }
    this.close(false);
    const url = `/api/sessions/${encodeURIComponent(this.sessionId)}/events?after=${this.lastSeq}`;
    this.onStateChange("connecting");
    const source = new EventSource(url);
    this.source = source;

    source.onopen = () => {
      this.retryDelay = 1000;
      this.onStateChange("open");
    };

    source.onerror = () => {
      if (this.closed) {
        return;
      }
      this.onStateChange("reconnecting");
      // EventSource 自带重连，但它会丢 after 参数；这里自己控制节奏。
      this.close(false);
      this.reconnectTimer = setTimeout(() => this.connect(), this.retryDelay);
      this.retryDelay = Math.min(this.retryDelay * 2, 15000);
    };

    // EventSource 的 onmessage 只在没有 event 名时触发，所以这里显式列出已知事件名。
    for (const name of [
      "plan.task.created",
      "plan.task.status",
      "plan.instruction.issued",
      "plan.revised",
      "execution.tool.call",
      "execution.tool.result",
      "execution.subagent.spawned",
      "execution.subagent.status",
      "execution.subagent.finished",
      "execution.delegate.started",
      "execution.delegate.done",
      "execution.error",
      "execution.retry",
      "execution.summary",
      "execution.approval.requested",
      "execution.approval.resolved",
      "execution.question.asked",
      "execution.question.answered",
      "execution.delta",
      "eval.evaluation.result",
      "eval.feedback",
      "eval.goal.outcome",
      "context.compaction.started",
      "context.compaction.done",
      "context.compaction.skipped",
      "system.run.state",
      "system.role.call",
      "system.role.fallback",
      "system.notice",
      "system.error",
      "system.done",
    ]) {
      source.addEventListener(name, (event) => this.handleEvent(name, event));
    }
  }

  handleEvent(name, event) {
    let payload = null;
    try {
      payload = JSON.parse(event.data);
    } catch {
      return;
    }
    if (name === "execution.delta") {
      // 瞬时帧：不带 id，不推进 lastSeq。
      this.handlers.onDelta?.(payload);
      return;
    }
    const seq = Number(event.lastEventId || payload?.seq || 0);
    if (seq && seq <= this.lastSeq) {
      return; // 幂等：重复投递不重复应用
    }
    if (seq) {
      this.lastSeq = seq;
    }
    this.handlers.onChannelMessage?.(payload);
  }

  close(permanent = true) {
    if (permanent) {
      this.closed = true;
    }
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    if (this.source) {
      this.source.close();
      this.source = null;
    }
    if (permanent) {
      this.onStateChange("closed");
    }
  }
}
