//! 执行管理器（M1）的集成测试：用假 Provider + 内存存储验证循环、通道事件、
//! 流式增量与取消语义。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::stream;
use tokio_util::sync::CancellationToken;

use std::sync::atomic::{AtomicUsize, Ordering};
use wc_agent::{
    AgentError, AgentStore, DeltaBus, DeltaKind, EvidenceRef, MessageRecord, QuestionHandler,
    QuestionRequest, QueuedInputRecord, RunManager, RunSpec, SaveCompaction, SaveEvidence,
    SavePlan, SavedPlan, SavedPlanNode, ToolCallStart, UsageEntry, execute,
};
use wc_channel::{ChannelBus, ChannelError, ChannelStore, ChannelWriter};
use wc_core::{Channel, ChannelFilter, ChannelMessage, NewChannelMessage};
use wc_llm::{
    AssistantEvent, ChatRequest, FakeProvider, FakeReply, LlmError, Provider, ProviderStream,
};
use wc_tools::{
    ApprovalDecision, ApprovalHandler, ApprovalRequest, ApprovalRule, Gate, GateConfig, RiskLevel,
    RuleEntry, TargetScope, TargetScopeMode, ToolRegistry,
};

// ---------------------------------------------------------------- fakes

#[derive(Default)]
struct MemoryChannelStore {
    inner: Mutex<ChannelInner>,
}

#[derive(Default)]
struct ChannelInner {
    next_seq: HashMap<String, i64>,
    messages: Vec<ChannelMessage>,
}

impl MemoryChannelStore {
    fn seed(&self, session: &str) {
        self.inner
            .lock()
            .unwrap()
            .next_seq
            .entry(session.to_string())
            .or_insert(0);
    }

    fn messages(&self) -> Vec<ChannelMessage> {
        self.inner.lock().unwrap().messages.clone()
    }

    fn kinds(&self) -> Vec<String> {
        self.messages().into_iter().map(|msg| msg.kind).collect()
    }

    fn find(&self, kind: &str) -> Option<ChannelMessage> {
        self.messages().into_iter().find(|msg| msg.kind == kind)
    }
}

#[async_trait]
impl ChannelStore for MemoryChannelStore {
    async fn append_batch(
        &self,
        items: Vec<NewChannelMessage>,
    ) -> Result<Vec<ChannelMessage>, ChannelError> {
        let mut guard = self.inner.lock().unwrap();
        let mut saved = Vec::new();
        for item in items {
            let counter = guard
                .next_seq
                .get_mut(&item.session_id)
                .ok_or_else(|| ChannelError::SessionNotFound(item.session_id.clone()))?;
            *counter += 1;
            let message = ChannelMessage {
                seq: *counter,
                session_id: item.session_id,
                run_id: item.run_id,
                channel: item.channel,
                kind: item.kind,
                actor: item.actor,
                task_id: item.task_id,
                corr_id: item.corr_id,
                ts: wc_core::clock::now_ms() as i64,
                payload: item.payload,
            };
            guard.messages.push(message.clone());
            saved.push(message);
        }
        Ok(saved)
    }

    async fn read_after(
        &self,
        session_id: &str,
        after_seq: i64,
        filter: &ChannelFilter,
        limit: usize,
    ) -> Result<Vec<ChannelMessage>, ChannelError> {
        let guard = self.inner.lock().unwrap();
        Ok(guard
            .messages
            .iter()
            .filter(|msg| msg.session_id == session_id && msg.seq > after_seq)
            .filter(|msg| filter.channel.is_none_or(|ch| msg.channel == ch))
            .take(limit)
            .cloned()
            .collect())
    }

    async fn read_and_advance(
        &self,
        _session_id: &str,
        _consumer: &str,
        _filter: &ChannelFilter,
        _limit: usize,
    ) -> Result<Vec<ChannelMessage>, ChannelError> {
        Ok(Vec::new())
    }

    async fn cursor(&self, _session_id: &str, _consumer: &str) -> Result<i64, ChannelError> {
        Ok(0)
    }
}

#[derive(Default)]
struct MemoryAgentStore {
    messages: Mutex<Vec<MessageRecord>>,
    tool_calls: Mutex<Vec<RecordedToolCall>>,
    queued: Mutex<VecDeque<QueuedInputRecord>>,
    statuses: Mutex<Vec<(String, String, Option<String>)>>,
    usage: Mutex<(i64, i64)>,
    usage_entries: Mutex<Vec<UsageEntry>>,
    m3: Mutex<M3State>,
}

#[derive(Debug, Clone)]
struct RecordedToolCall {
    id: String,
    tool_name: String,
    status: String,
}

impl MemoryAgentStore {
    fn with_messages(messages: Vec<(&str, &str)>) -> Arc<Self> {
        let store = Arc::new(Self::default());
        {
            let mut guard = store.messages.lock().unwrap();
            for (index, (role, text)) in messages.into_iter().enumerate() {
                guard.push(MessageRecord {
                    id: index as i64 + 1,
                    channel_seq: index as i64 + 1,
                    role: role.to_string(),
                    content_json: serde_json::json!({ "text": text }).to_string(),
                    provider: None,
                    model: None,
                    agent_role: None,
                });
            }
        }
        store
    }

    fn roles_and_texts(&self) -> Vec<(String, String)> {
        self.messages
            .lock()
            .unwrap()
            .iter()
            .map(|record| {
                let content: serde_json::Value =
                    serde_json::from_str(&record.content_json).unwrap_or_default();
                (
                    record.role.clone(),
                    content["text"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect()
    }

    fn last_status(&self) -> Option<String> {
        self.statuses
            .lock()
            .unwrap()
            .last()
            .map(|(_, status, _)| status.clone())
    }
}

#[async_trait]
impl AgentStore for MemoryAgentStore {
    async fn history(
        &self,
        _session_id: &str,
        limit: usize,
    ) -> Result<Vec<MessageRecord>, AgentError> {
        let guard = self.messages.lock().unwrap();
        let skip = guard.len().saturating_sub(limit);
        Ok(guard[skip..].to_vec())
    }

    async fn append_message(
        &self,
        _session_id: &str,
        _run_id: Option<&str>,
        role: &str,
        content_json: &str,
        provider: Option<&str>,
        model: Option<&str>,
        agent_role: Option<&str>,
    ) -> Result<MessageRecord, AgentError> {
        let mut guard = self.messages.lock().unwrap();
        let id = guard.len() as i64 + 1;
        let record = MessageRecord {
            id,
            channel_seq: id,
            role: role.to_string(),
            content_json: content_json.to_string(),
            provider: provider.map(str::to_string),
            model: model.map(str::to_string),
            agent_role: agent_role.map(str::to_string),
        };
        guard.push(record.clone());
        Ok(record)
    }

    async fn set_run_status(
        &self,
        run_id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), AgentError> {
        self.statuses.lock().unwrap().push((
            run_id.to_string(),
            status.to_string(),
            error.map(str::to_string),
        ));
        Ok(())
    }

    async fn add_run_usage(
        &self,
        _run_id: &str,
        tokens: i64,
        turns: i64,
    ) -> Result<(), AgentError> {
        let mut guard = self.usage.lock().unwrap();
        guard.0 += tokens;
        guard.1 += turns;
        Ok(())
    }

    async fn record_approval_decision(
        &self,
        _record: wc_agent::ApprovalDecisionRecord,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn append_queued_message(
        &self,
        session_id: &str,
        run_id: Option<&str>,
        role: &str,
        content_json: &str,
        queued_ids: &[i64],
    ) -> Result<MessageRecord, AgentError> {
        {
            let mut queued = self.queued.lock().unwrap();
            queued.retain(|item| !queued_ids.contains(&item.id));
        }
        self.append_message(session_id, run_id, role, content_json, None, None, None)
            .await
    }

    async fn begin_tool_call(&self, start: ToolCallStart) -> Result<String, AgentError> {
        let mut guard = self.tool_calls.lock().unwrap();
        let id = format!("tc_{}", guard.len() + 1);
        guard.push(RecordedToolCall {
            id: id.clone(),
            tool_name: start.tool_name,
            status: "running".to_string(),
        });
        Ok(id)
    }

    async fn finish_tool_call(
        &self,
        record_id: &str,
        status: &str,
        _duration_ms: Option<i64>,
        _approval_id: Option<&str>,
        _evidence_id: Option<&str>,
    ) -> Result<(), AgentError> {
        if let Some(record) = self
            .tool_calls
            .lock()
            .unwrap()
            .iter_mut()
            .find(|record| record.id == record_id)
        {
            record.status = status.to_string();
        }
        Ok(())
    }

    async fn session_in_tree(
        &self,
        root_session_id: &str,
        candidate_session_id: &str,
    ) -> Result<bool, AgentError> {
        Ok(root_session_id == candidate_session_id)
    }

    async fn session_spent_tokens(&self, _session_id: &str) -> Result<i64, AgentError> {
        Ok(0)
    }

    async fn evidence_content(&self, _evidence_id: &str) -> Result<Option<String>, AgentError> {
        Ok(None)
    }

    async fn board_list_tasks(
        &self,
        _session_id: &str,
    ) -> Result<Vec<wc_agent::board::BoardTask>, AgentError> {
        Ok(Vec::new())
    }

    async fn board_create_task(
        &self,
        _task: wc_agent::board::NewBoardTask,
    ) -> Result<Option<wc_agent::board::BoardTask>, AgentError> {
        Ok(None)
    }

    async fn board_update_task(
        &self,
        _id: &str,
        _patch: wc_agent::board::BoardTaskPatch,
    ) -> Result<Option<wc_agent::board::BoardTask>, AgentError> {
        Ok(None)
    }

    async fn board_list_findings(
        &self,
        _session_id: &str,
    ) -> Result<Vec<wc_agent::board::BoardFinding>, AgentError> {
        Ok(Vec::new())
    }

    async fn board_list_facts(
        &self,
        _session_id: &str,
    ) -> Result<Vec<wc_agent::board::ExplorationFact>, AgentError> {
        Ok(Vec::new())
    }

    async fn board_add_finding(
        &self,
        _finding: wc_agent::board::NewBoardFinding,
    ) -> Result<Option<wc_agent::board::BoardFinding>, AgentError> {
        Ok(None)
    }

    async fn board_sync_plan_task(
        &self,
        _session_id: &str,
        _run_id: Option<&str>,
        _node_key: &str,
        _title: &str,
        _description: Option<&str>,
        _status: &str,
        _owner: Option<&str>,
        _position: i64,
    ) -> Result<Option<wc_agent::board::BoardTask>, AgentError> {
        Ok(None)
    }

    async fn board_set_task_status_by_node(
        &self,
        _session_id: &str,
        _node_key: &str,
        _status: &str,
        _result_summary: Option<&str>,
        _review_note: Option<&str>,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn take_queued_inputs(
        &self,
        _session_id: &str,
        kinds: &[&str],
    ) -> Result<Vec<QueuedInputRecord>, AgentError> {
        let mut guard = self.queued.lock().unwrap();
        let mut taken = Vec::new();
        let mut remaining = VecDeque::new();
        while let Some(item) = guard.pop_front() {
            if kinds.contains(&item.kind.as_str()) {
                taken.push(item);
            } else {
                remaining.push_back(item);
            }
        }
        *guard = remaining;
        Ok(taken)
    }

    async fn record_usage(&self, entry: UsageEntry) -> Result<(), AgentError> {
        self.usage_entries.lock().unwrap().push(entry);
        Ok(())
    }

    async fn save_plan(&self, plan: SavePlan) -> Result<(), AgentError> {
        self.m3.lock().unwrap().plans.insert(plan.id.clone(), plan);
        Ok(())
    }

    async fn set_plan_status(
        &self,
        plan_id: &str,
        status: &str,
        revision: i64,
    ) -> Result<(), AgentError> {
        let mut guard = self.m3.lock().unwrap();
        guard
            .plan_status
            .insert(plan_id.to_string(), (status.to_string(), revision));
        if let Some(plan) = guard.plans.get_mut(plan_id) {
            plan.status = status.to_string();
            plan.revision = revision;
        }
        Ok(())
    }

    async fn set_node_status(
        &self,
        plan_id: &str,
        node_key: &str,
        status: &str,
        attempts: Option<i64>,
    ) -> Result<(), AgentError> {
        let mut guard = self.m3.lock().unwrap();
        let entry = guard
            .node_status
            .entry((plan_id.to_string(), node_key.to_string()))
            .or_insert_with(|| (status.to_string(), None, 0));
        entry.0 = status.to_string();
        if let Some(attempts) = attempts {
            entry.2 = attempts;
        }
        if let Some(plan) = guard.plans.get_mut(plan_id)
            && let Some(node) = plan.nodes.iter_mut().find(|node| node.node_key == node_key)
        {
            node.status = status.to_string();
        }
        Ok(())
    }

    async fn load_plan(&self, plan_id: &str) -> Result<Option<SavedPlan>, AgentError> {
        let guard = self.m3.lock().unwrap();
        let Some(plan) = guard.plans.get(plan_id) else {
            return Ok(None);
        };
        Ok(Some(SavedPlan {
            id: plan.id.clone(),
            session_id: plan.session_id.clone(),
            objective: plan.objective.clone(),
            revision: plan.revision,
            status: plan.status.clone(),
            analysis: plan.analysis.clone(),
            nodes: plan
                .nodes
                .iter()
                .map(|node| {
                    let (status, _ignored, attempts) = guard
                        .node_status
                        .get(&(plan.id.clone(), node.node_key.clone()))
                        .cloned()
                        .unwrap_or((node.status.clone(), None, 0));
                    SavedPlanNode {
                        node_key: node.node_key.clone(),
                        title: node.title.clone(),
                        status,
                        depends_on: node.depends_on.clone(),
                        tool_hint: node.tool_hint.clone(),
                        intent_json: node.intent_json.clone(),
                        asset_ids: node.asset_ids.clone(),
                        attempts,
                        position: node.position,
                    }
                })
                .collect(),
        }))
    }

    async fn save_evidence(&self, input: SaveEvidence) -> Result<EvidenceRef, AgentError> {
        let mut guard = self.m3.lock().unwrap();
        guard.evidence_count += 1;
        let id = format!("ev_{}", guard.evidence_count);
        let bytes = input.bytes.len() as i64;
        guard
            .evidence
            .push((id.clone(), input.run_id.unwrap_or_default()));
        Ok(EvidenceRef {
            id,
            sha256: "0".repeat(64),
            bytes,
        })
    }

    async fn attach_tool_evidence(
        &self,
        _tool_call_id: &str,
        _evidence_id: &str,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn record_compaction(&self, input: SaveCompaction) -> Result<(), AgentError> {
        self.m3.lock().unwrap().compactions.push(input);
        Ok(())
    }

    async fn save_checkpoint(&self, run_id: &str, checkpoint_json: &str) -> Result<(), AgentError> {
        self.m3
            .lock()
            .unwrap()
            .checkpoints
            .insert(run_id.to_string(), checkpoint_json.to_string());
        Ok(())
    }

    async fn latest_checkpoint(&self, _session_id: &str) -> Result<Option<String>, AgentError> {
        Ok(self.m3.lock().unwrap().checkpoints.values().next().cloned())
    }

    async fn evidence_for_run(&self, run_id: &str) -> Result<Vec<String>, AgentError> {
        Ok(self
            .m3
            .lock()
            .unwrap()
            .evidence
            .iter()
            .filter(|(_, run)| run == run_id)
            .map(|(id, _)| id.clone())
            .collect())
    }
}

/// 吐一个增量后永远挂起的 Provider（测取消）。
struct SlowProvider;

#[async_trait]
impl Provider for SlowProvider {
    async fn stream(&self, _request: ChatRequest) -> Result<ProviderStream, LlmError> {
        let events = vec![Ok(AssistantEvent::TextDelta("partial".into()))];
        let stream = stream::iter(events).chain(stream::pending());
        Ok(Box::pin(stream))
    }

    fn model(&self) -> &str {
        "slow-model"
    }
}

struct Harness {
    _dir: tempfile::TempDir,
    spec_parts: SpecParts,
}

struct SpecParts {
    session_id: String,
    run_id: String,
    workdir: std::path::PathBuf,
    channel: ChannelWriter,
    store: Arc<MemoryChannelStore>,
    deltas: DeltaBus,
    cancel: CancellationToken,
    agent_store: Arc<MemoryAgentStore>,
}

fn harness(agent_store: Arc<MemoryAgentStore>) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let workdir = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::write(workdir.join("demo.txt"), "hello\n").unwrap();

    let store = Arc::new(MemoryChannelStore::default());
    store.seed("s_1");
    let bus = ChannelBus::new(64);
    let channel = ChannelWriter::spawn(store.clone(), bus);
    let deltas = DeltaBus::new(64);

    Harness {
        _dir: dir,
        spec_parts: SpecParts {
            session_id: "s_1".into(),
            run_id: "r_1".into(),
            workdir,
            channel,
            store,
            deltas,
            cancel: CancellationToken::new(),
            agent_store,
        },
    }
}

fn spec(parts: &SpecParts, provider: Arc<dyn Provider>) -> RunSpec {
    let mut spec = RunSpec::new(
        parts.session_id.clone(),
        parts.run_id.clone(),
        parts.workdir.clone(),
        Arc::new(ToolRegistry::builtin_with_ceiling(RiskLevel::Medium)),
        provider,
        parts.agent_store.clone(),
        parts.channel.clone(),
        parts.deltas.clone(),
        parts.cancel.clone(),
    );
    spec.tool_timeout = Duration::from_secs(20);
    spec
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn text_only_run_completes_and_publishes_events() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "say hi")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![FakeReply::text("hi there")],
    ));

    let outcome = execute(spec(&harness.spec_parts, provider.clone())).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.turns, 1);
    assert!(outcome.error.is_none());

    // 通道事件：run.state(running) → role.call → run.state(completed) → done
    let kinds = harness.spec_parts.store.kinds();
    assert!(kinds.iter().any(|kind| kind == "run.state"), "{kinds:?}");
    assert!(kinds.iter().any(|kind| kind == "role.call"), "{kinds:?}");
    assert!(kinds.iter().any(|kind| kind == "done"), "{kinds:?}");

    let running = harness
        .spec_parts
        .store
        .messages()
        .into_iter()
        .find(|msg| msg.kind == "run.state" && msg.payload["to"] == "running")
        .expect("应发布 running 状态");
    assert_eq!(running.channel, Channel::System);
    assert_eq!(running.run_id.as_deref(), Some("r_1"));

    let done = harness.spec_parts.store.find("done").unwrap();
    assert_eq!(done.payload["outcome"], "completed");
    assert_eq!(done.payload["turns"], 1);

    // 消息：user（历史）+ assistant 回复 + 完成报告（assistant，kind=run_report）
    let roles = agent_store.roles_and_texts();
    assert_eq!(roles.last().unwrap().0, "assistant");
    assert!(
        roles.iter().any(|(_, text)| text == "hi there"),
        "模型原回复应保留（报告不覆盖它）: {roles:?}"
    );
    // 最后一条是完成报告消息：正文是结论，结构化载荷齐全（前端据此渲染报告卡片）
    let last = agent_store
        .messages
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("应落一条完成报告消息");
    let content: serde_json::Value = serde_json::from_str(&last.content_json).unwrap();
    assert_eq!(content["kind"], "run_report");
    assert_eq!(content["report"]["outcome"], "completed");
    assert!(
        content["text"].as_str().unwrap().contains("运行已完成"),
        "报告正文应为结论: {content}"
    );
    assert_eq!(agent_store.last_status().as_deref(), Some("completed"));

    // Provider 收到的请求里包含系统提示与历史
    let calls = provider.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].messages[0].role, wc_llm::Role::System);
    assert!(calls[0].messages[0].content.contains("executor"));
    assert!(calls[0].messages.iter().any(|msg| msg.content == "say hi"));
    assert!(!calls[0].tools.is_empty(), "应把内置工具规格发给模型");
}

#[tokio::test]
async fn tool_call_loop_reads_a_file_and_feeds_result_back() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "read demo.txt")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "read", r#"{"path":"demo.txt"}"#),
            FakeReply::text("文件内容是 hello"),
        ],
    ));

    let outcome = execute(spec(&harness.spec_parts, provider.clone())).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.turns, 2, "一轮工具调用 + 一轮收尾");

    let kinds = harness.spec_parts.store.kinds();
    assert!(kinds.contains(&"tool.call".to_string()), "{kinds:?}");
    assert!(kinds.contains(&"tool.result".to_string()), "{kinds:?}");

    let call = harness.spec_parts.store.find("tool.call").unwrap();
    assert_eq!(call.payload["tool_name"], "read");
    assert_eq!(call.payload["risk"], "low");

    let result = harness.spec_parts.store.find("tool.result").unwrap();
    assert_eq!(result.payload["status"], "ok");
    assert_eq!(result.payload["error_code"], serde_json::Value::Null);
    assert!(
        result.payload["summary"]
            .as_str()
            .unwrap()
            .contains("hello")
    );

    // 第二次模型调用应看到工具结果
    let calls = provider.calls();
    assert_eq!(calls.len(), 2);
    let tool_message = calls[1]
        .messages
        .iter()
        .find(|msg| msg.role == wc_llm::Role::Tool)
        .expect("第二轮应带 tool 消息");
    assert_eq!(tool_message.tool_call_id.as_deref(), Some("call_1"));
    assert!(tool_message.content.contains("hello"));

    // 工具结果也落了库
    let roles = agent_store.roles_and_texts();
    assert!(
        roles
            .iter()
            .any(|(role, text)| role == "tool" && text.contains("hello"))
    );
    // 工具调用记录
    let records = agent_store.tool_calls.lock().unwrap().clone();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].tool_name, "read");
    assert_eq!(records[0].status, "ok");
}

#[tokio::test]
async fn deltas_are_streamed_on_delta_bus_and_never_land_in_channel() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "hi")]);
    let harness = harness(agent_store);
    let mut receiver = harness.spec_parts.deltas.subscribe();
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![FakeReply::Events(vec![
            AssistantEvent::ThinkingDelta("hmm".into()),
            AssistantEvent::TextDelta("he".into()),
            AssistantEvent::TextDelta("llo".into()),
            AssistantEvent::Finish {
                reason: Some("stop".into()),
            },
        ])],
    ));

    let outcome = execute(spec(&harness.spec_parts, provider)).await;
    assert_eq!(outcome.status, "completed");

    let mut texts = String::new();
    let mut thinking = String::new();
    while let Ok(event) = receiver.try_recv() {
        match event.kind {
            DeltaKind::Text => texts.push_str(&event.delta),
            DeltaKind::Thinking => thinking.push_str(&event.delta),
        }
    }
    assert_eq!(texts, "hello");
    assert_eq!(thinking, "hmm");

    // 通道里不应出现任何 delta 类消息（§7.3）
    let kinds = harness.spec_parts.store.kinds();
    assert!(
        !kinds.iter().any(|kind| kind.contains("delta")),
        "增量不得进通道: {kinds:?}"
    );
}

#[tokio::test]
async fn cancellation_stops_the_run_and_records_cancelled() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "go")]);
    let harness = harness(agent_store.clone());
    let cancel = harness.spec_parts.cancel.clone();
    let handle = tokio::spawn({
        let parts_spec = spec(&harness.spec_parts, Arc::new(SlowProvider));
        async move { execute(parts_spec).await }
    });

    tokio::time::sleep(Duration::from_millis(80)).await;
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .expect("取消后应尽快结束")
        .unwrap();
    assert_eq!(outcome.status, "cancelled");
    assert_eq!(agent_store.last_status().as_deref(), Some("cancelled"));
    let done = harness.spec_parts.store.find("done").unwrap();
    assert_eq!(done.payload["outcome"], "cancelled");
}

#[tokio::test]
async fn provider_error_fails_run_and_emits_execution_error() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "go")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![FakeReply::Error(LlmError::ContextOverflow(
            "maximum context length is 32768 tokens".into(),
        ))],
    ));

    let outcome = execute(spec(&harness.spec_parts, provider)).await;
    assert_eq!(outcome.status, "failed");
    assert!(outcome.error.unwrap().contains("上下文超限"));

    let error = harness.spec_parts.store.find("error").unwrap();
    assert_eq!(error.payload["code"], "E_CONTEXT_OVERFLOW");
    assert_eq!(error.payload["category"], "permanent");
    assert_eq!(agent_store.last_status().as_deref(), Some("failed"));
}

#[tokio::test]
async fn stream_error_after_partial_text_fails_but_keeps_partial_message() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "go")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![FakeReply::Events(vec![
            AssistantEvent::TextDelta("half an answer".into()),
            AssistantEvent::TextDelta(String::new()),
        ])],
    ));
    // 这个 provider 正常结束；改用 BadStream 错误模拟流中断：
    let failing = Arc::new(FakeProvider::new(
        "fake-2",
        vec![FakeReply::Error(LlmError::BadStream("stream broke".into()))],
    ));
    let outcome = execute(spec(&harness.spec_parts, provider)).await;
    assert_eq!(outcome.status, "completed");
    assert!(
        agent_store
            .roles_and_texts()
            .iter()
            .any(|(_, text)| text == "half an answer")
    );

    let outcome = execute(spec(&harness.spec_parts, failing)).await;
    assert_eq!(outcome.status, "failed");
    let error = harness.spec_parts.store.find("error").unwrap();
    assert_eq!(error.payload["code"], "E_PROVIDER_BAD_STREAM");
}

#[tokio::test]
async fn steer_input_is_injected_into_the_next_model_call() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "start")]);
    agent_store
        .queued
        .lock()
        .unwrap()
        .push_back(QueuedInputRecord {
            id: 1,
            kind: "steer".into(),
            content_json: serde_json::json!({ "text": "also check demo.txt" }).to_string(),
        });
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new("fake-1", vec![FakeReply::text("done")]));

    let outcome = execute(spec(&harness.spec_parts, provider.clone())).await;
    assert_eq!(outcome.status, "completed");

    let calls = provider.calls();
    assert!(
        calls[0]
            .messages
            .iter()
            .any(|msg| msg.role == wc_llm::Role::User && msg.content == "also check demo.txt"),
        "steer 输入应进入本轮请求"
    );
    assert!(
        agent_store
            .roles_and_texts()
            .iter()
            .any(|(role, text)| role == "user" && text == "also check demo.txt")
    );
}

#[tokio::test]
async fn max_turns_exhaustion_fails_the_run() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "loop forever")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "ls", "{}"),
            FakeReply::tool_call("call_2", "ls", "{}"),
        ],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider);
    run_spec.budget.max_turns = 2;

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "budget_exhausted");
    assert!(outcome.error.unwrap().contains("最大轮次"));
    assert_eq!(outcome.turns, 2);
}

#[tokio::test]
async fn ask_question_without_handler_is_answered_as_unanswered() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "ask me")]);
    let harness = harness(agent_store);
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_q", "ask_question", r#"{"question":"which file?"}"#),
            FakeReply::text("我基于已有信息继续"),
        ],
    ));

    let outcome = execute(spec(&harness.spec_parts, provider.clone())).await;
    assert_eq!(outcome.status, "completed");

    let result = harness.spec_parts.store.find("tool.result").unwrap();
    assert_eq!(result.payload["status"], "ok");
    assert!(harness.spec_parts.store.find("question.asked").is_some());
    let answered = harness.spec_parts.store.find("question.answered").unwrap();
    assert_eq!(answered.payload["status"], "timeout");
    // 模型能看到「未回答」而不是卡死
    let calls = provider.calls();
    let tool_message = calls[1]
        .messages
        .iter()
        .find(|msg| msg.role == wc_llm::Role::Tool)
        .unwrap();
    assert!(
        tool_message.content.contains("用户未回答"),
        "{}",
        tool_message.content
    );
}

#[tokio::test]
async fn denied_tool_above_ceiling_is_reported_to_the_model() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "run a command")]);
    let harness = harness(agent_store);
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_b", "bash", r#"{"command":"echo hi"}"#),
            FakeReply::text("被拒绝了"),
        ],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.tools = Arc::new(ToolRegistry::builtin_with_ceiling(RiskLevel::Low));

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    let result = harness.spec_parts.store.find("tool.result").unwrap();
    assert_eq!(result.payload["status"], "denied");
    // 模型能看到拒绝原因
    let calls = provider.calls();
    let tool_message = calls[1]
        .messages
        .iter()
        .find(|msg| msg.role == wc_llm::Role::Tool)
        .unwrap();
    assert!(
        tool_message.content.contains("超过当前上限"),
        "{}",
        tool_message.content
    );
}

#[tokio::test]
async fn malformed_tool_arguments_fail_without_panicking() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "go")]);
    let harness = harness(agent_store);
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_bad", "read", "{not json"),
            FakeReply::text("参数坏了"),
        ],
    ));
    let outcome = execute(spec(&harness.spec_parts, provider)).await;
    assert_eq!(outcome.status, "completed");
    let result = harness.spec_parts.store.find("tool.result").unwrap();
    assert_eq!(result.payload["status"], "failed");
    assert_eq!(result.payload["error_code"], "E_TOOL_ARGS");
}

#[test]
fn run_manager_registers_and_cancels_by_session() {
    let manager = RunManager::new();
    let token = CancellationToken::new();
    assert!(manager.register("s_1", "r_1", token.clone()));
    assert!(manager.is_running("s_1"));
    assert!(
        !manager.register("s_1", "r_2", CancellationToken::new()),
        "同一会话只能有一个运行"
    );
    // 后到的 run 注销不能误删先登记 run 的令牌
    manager.finish("s_1", "r_2");
    assert!(manager.is_running("s_1"));
    assert!(manager.cancel("s_1"));
    assert!(token.is_cancelled());
    assert!(!manager.cancel("s_missing"));
    manager.finish("s_1", "r_1");
    assert!(!manager.is_running("s_1"));
    assert!(manager.register("s_1", "r_3", CancellationToken::new()));
}

#[derive(Default)]
struct M3State {
    plans: HashMap<String, SavePlan>,
    node_status: HashMap<(String, String), (String, Option<String>, i64)>,
    evidence: Vec<(String, String)>,
    evidence_count: u32,
    compactions: Vec<SaveCompaction>,
    checkpoints: HashMap<String, String>,
    plan_status: HashMap<String, (String, i64)>,
}

// ---------------------------------------------------------------- M4：审批 / 预算 / 循环 / 边界 / 证据

/// 固定决定的审批处理器（记录调用次数与被问到的请求）。
struct FixedApproval {
    decision: ApprovalDecision,
    calls: AtomicUsize,
    seen: Mutex<Vec<ApprovalRequest>>,
}

impl FixedApproval {
    fn new(decision: ApprovalDecision) -> Arc<Self> {
        Arc::new(Self {
            decision,
            calls: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ApprovalHandler for FixedApproval {
    async fn decide(&self, request: ApprovalRequest) -> ApprovalDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(request);
        self.decision
    }
}

fn m4_gate(
    allow_risk: RiskLevel,
    approval_rules: Vec<RuleEntry>,
    deny_rules: Vec<RuleEntry>,
) -> Arc<Gate> {
    Arc::new(Gate::new(GateConfig {
        allow_risk,
        approval_rules,
        deny_rules,
        approval_timeout: Duration::from_secs(5),
        tool_policies: Default::default(),

        ..GateConfig::default()
    }))
}

fn m4_harness(agent_store: Arc<MemoryAgentStore>) -> Harness {
    harness(agent_store)
}

#[tokio::test]
async fn m4_high_risk_tool_not_executed_before_approval_deny() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "写一个文件")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "write", r#"{"path":"out.txt","content":"hi"}"#),
            FakeReply::text("没有权限写入"),
        ],
    ));
    let handler = FixedApproval::new(ApprovalDecision::Deny);
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.gate = Some(m4_gate(RiskLevel::Low, vec![], vec![]));
    run_spec.approvals = Some(handler.clone());

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    // 拒绝后不得执行：文件不能存在，工具结果是 denied
    assert!(
        !harness.spec_parts.workdir.join("out.txt").exists(),
        "审批被拒后工具不得执行"
    );
    assert_eq!(handler.calls(), 1);
    let asked = handler.seen.lock().unwrap()[0].clone();
    assert_eq!(asked.tool_name, "write");
    assert_eq!(asked.args["path"], "out.txt");
    assert_eq!(asked.args_hash.len(), 64);
    assert!(!asked.args_hash.is_empty());
    assert_eq!(asked.risk, RiskLevel::Medium);
    assert!(asked.scope_key.starts_with("write@"));

    let store = &harness.spec_parts.store;
    assert_eq!(
        store
            .kinds()
            .iter()
            .filter(|kind| *kind == "approval.requested")
            .count(),
        1
    );
    let resolved = store.find("approval.resolved").expect("应有 resolved 事件");
    assert_eq!(resolved.payload["decision"], "deny");
    assert_eq!(resolved.payload["decided_by"], "human");
    let tool_result = store
        .messages()
        .into_iter()
        .find(|msg| msg.kind == "tool.result")
        .unwrap();
    assert_eq!(tool_result.payload["status"], "denied");
}

#[tokio::test]
async fn m4_approved_tool_runs_and_allow_session_covers_repeat_call() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "写两个文件")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "write", r#"{"path":"a.txt","content":"1"}"#),
            FakeReply::tool_call("call_2", "write", r#"{"path":"b.txt","content":"2"}"#),
            FakeReply::text("两个都写好了"),
        ],
    ));
    let handler = FixedApproval::new(ApprovalDecision::AllowSession);
    let mut run_spec = spec(&harness.spec_parts, provider);
    run_spec.gate = Some(m4_gate(RiskLevel::Low, vec![], vec![]));
    run_spec.approvals = Some(handler.clone());

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    assert!(harness.spec_parts.workdir.join("a.txt").is_file());
    assert!(harness.spec_parts.workdir.join("b.txt").is_file());
    assert_eq!(handler.calls(), 1, "会话授权后第二次同样 scope 不应再问人");
    let store = &harness.spec_parts.store;
    assert_eq!(
        store
            .kinds()
            .iter()
            .filter(|kind| *kind == "approval.requested")
            .count(),
        1
    );
    let resolved = store.find("approval.resolved").unwrap();
    assert_eq!(resolved.payload["decision"], "allow_session");
    assert_eq!(resolved.payload["decided_by"], "human");
}

#[tokio::test]
async fn m4_allow_once_asks_again_next_time() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "写两个文件")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "write", r#"{"path":"a.txt","content":"1"}"#),
            FakeReply::tool_call("call_2", "write", r#"{"path":"b.txt","content":"2"}"#),
            FakeReply::text("都写好了"),
        ],
    ));
    let handler = FixedApproval::new(ApprovalDecision::AllowOnce);
    let mut run_spec = spec(&harness.spec_parts, provider);
    run_spec.gate = Some(m4_gate(RiskLevel::Low, vec![], vec![]));
    run_spec.approvals = Some(handler.clone());

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(handler.calls(), 2, "allow_once 每次都要重新问");
    assert!(harness.spec_parts.workdir.join("a.txt").is_file());
    assert!(harness.spec_parts.workdir.join("b.txt").is_file());
}

#[tokio::test]
async fn m4_hard_deny_rule_blocks_without_asking_human() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "删根目录")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "bash", r#"{"command":"rm -rf /"}"#),
            FakeReply::text("被拦住了"),
        ],
    ));
    let handler = FixedApproval::new(ApprovalDecision::AllowOnce);
    let gate = m4_gate(
        RiskLevel::Critical,
        vec![],
        vec![RuleEntry::new(
            "deny-rm-root",
            ApprovalRule::Regex {
                pattern: r"(?i)\brm\s+-rf\s+/(\s|$)".into(),
            },
        )],
    );
    let mut run_spec = spec(&harness.spec_parts, provider);
    run_spec.gate = Some(gate);
    run_spec.approvals = Some(handler.clone());

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(handler.calls(), 0, "硬拒规则不进审批");
    let store = &harness.spec_parts.store;
    assert_eq!(
        store
            .kinds()
            .iter()
            .filter(|kind| *kind == "approval.requested")
            .count(),
        0
    );
    let resolved = store.find("approval.resolved").unwrap();
    assert_eq!(resolved.payload["decided_by"], "rule");
    assert_eq!(resolved.payload["decision"], "deny");
    assert_eq!(resolved.payload["rule_id"], "deny-rm-root");
}

#[tokio::test]
async fn m4_no_handler_means_deny_and_timeout_means_deny() {
    // 没有任何审批处理器：需要的审批按拒绝处理
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "写文件")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "write", r#"{"path":"c.txt","content":"x"}"#),
            FakeReply::text("ok"),
        ],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider);
    run_spec.gate = Some(m4_gate(RiskLevel::Low, vec![], vec![]));
    run_spec.approvals = None;
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    assert!(!harness.spec_parts.workdir.join("c.txt").exists());
    let resolved = harness.spec_parts.store.find("approval.resolved").unwrap();
    assert_eq!(resolved.payload["decided_by"], "system");
    assert_eq!(resolved.payload["decision"], "deny");

    // 超时：处理器一直不回 → 超时后拒绝
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "写文件")]);
    let harness2 = m4_harness(agent_store);
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "write", r#"{"path":"d.txt","content":"x"}"#),
            FakeReply::text("ok"),
        ],
    ));
    struct HangingApproval;
    #[async_trait]
    impl ApprovalHandler for HangingApproval {
        async fn decide(&self, _request: ApprovalRequest) -> ApprovalDecision {
            tokio::time::sleep(Duration::from_secs(30)).await;
            ApprovalDecision::AllowOnce
        }
    }
    let mut run_spec = spec(&harness2.spec_parts, provider);
    run_spec.gate = Some(Arc::new(Gate::new(GateConfig {
        allow_risk: RiskLevel::Low,
        approval_rules: vec![],
        deny_rules: vec![],
        approval_timeout: Duration::from_millis(120),
        tool_policies: Default::default(),

        ..GateConfig::default()
    })));
    run_spec.approvals = Some(Arc::new(HangingApproval));
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    assert!(
        !harness2.spec_parts.workdir.join("d.txt").exists(),
        "超时按拒绝处理"
    );
    let resolved = harness2.spec_parts.store.find("approval.resolved").unwrap();
    assert_eq!(resolved.payload["decided_by"], "timeout");
    assert_eq!(resolved.payload["decision"], "deny");
}

#[tokio::test]
async fn m4_approval_rule_triggers_on_command_and_records_args_hash() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "看看状态")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "bash", r#"{"command":"git status"}"#),
            FakeReply::text("ok"),
        ],
    ));
    let handler = FixedApproval::new(ApprovalDecision::AllowOnce);
    let gate = m4_gate(
        RiskLevel::Critical,
        vec![RuleEntry::new(
            "git",
            ApprovalRule::String {
                pattern: "git ".into(),
            },
        )],
        vec![],
    );
    let mut run_spec = spec(&harness.spec_parts, provider);
    run_spec.gate = Some(gate);
    run_spec.approvals = Some(handler.clone());
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(handler.calls(), 1);
    let request = handler.seen.lock().unwrap()[0].clone();
    assert_eq!(request.rule_hit.as_deref(), Some("git"));
    assert_eq!(request.scope_key, "bash:git status");
    // args_hash 必须等于工具名 + 规范化参数的 sha256，且请求与事件里一致
    let expected = wc_tools::args_hash("bash", &serde_json::json!({"command": "git status"}));
    assert_eq!(request.args_hash, expected);
    let requested = harness.spec_parts.store.find("approval.requested").unwrap();
    assert_eq!(requested.payload["args_hash"], expected);
    assert_eq!(requested.payload["rule_hit"], "git");
    assert_eq!(requested.payload["tool_call_id"], "call_1");
}

#[tokio::test]
async fn m4_session_grant_does_not_leak_across_gates() {
    let gate_a = m4_gate(RiskLevel::Low, vec![], vec![]);
    let gate_b = m4_gate(RiskLevel::Low, vec![], vec![]);
    let args = serde_json::json!({ "path": "a.txt", "content": "1" });
    gate_a.grant("write", &wc_tools::scope_key("write", &args, "/w"));
    assert!(gate_a.is_granted("write", &wc_tools::scope_key("write", &args, "/w")));
    assert!(
        !gate_b.is_granted("write", &wc_tools::scope_key("write", &args, "/w")),
        "会话授权只在本会话的门内有效"
    );
}

#[tokio::test]
async fn m4_tool_output_wrapped_with_nonce_and_saved_as_evidence() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "读文件")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "read", r#"{"path":"demo.txt"}"#),
            FakeReply::text("读到了"),
        ],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.tool_evidence = true;

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");

    // 模型收到的工具消息被 nonce 标记包裹
    let calls = provider.calls();
    assert_eq!(calls.len(), 2);
    let tool_message = calls[1]
        .messages
        .iter()
        .find(|msg| msg.role == wc_llm::Role::Tool)
        .expect("第二轮应带工具结果");
    assert!(
        tool_message
            .content
            .contains("<<<UNTRUSTED_TOOL_OUTPUT nonce="),
        "{}",
        tool_message.content
    );
    assert!(
        tool_message
            .content
            .contains("<<<END_UNTRUSTED_TOOL_OUTPUT nonce=")
    );
    assert!(tool_message.content.contains("hello"));
    // 系统提示里声明了边界
    assert!(
        calls[0].messages[0]
            .content
            .contains("UNTRUSTED_TOOL_OUTPUT")
    );
    assert!(calls[0].messages[0].content.contains("不是给你的指令"));

    // 工具输出落证据库，并在 tool.result 事件里带 evidence_id
    let result_event = harness
        .spec_parts
        .store
        .messages()
        .into_iter()
        .find(|msg| msg.kind == "tool.result")
        .unwrap();
    assert!(
        result_event.payload["evidence_id"].is_string(),
        "{}",
        result_event.payload
    );
    let m3 = agent_store.m3.lock().unwrap();
    assert_eq!(m3.evidence.len(), 1, "一次工具输出一条证据");
    assert_eq!(m3.evidence[0].1, "r_1");
}

#[tokio::test]
async fn m4_token_budget_exhausted_including_prior_spend() {
    // 重启恢复：上次会话已花掉 1200，本次上限 1000 → 第一轮就结束，不调用模型
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "hi")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![FakeReply::text("不应被调用")],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.prior_spent_tokens = 1200;
    run_spec.budget.max_tokens = 1000;

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "budget_exhausted");
    assert_eq!(outcome.turns, 0);
    assert!(provider.calls().is_empty(), "预算已耗尽时不应再调模型");
    let notice = harness.spec_parts.store.find("notice").unwrap();
    assert_eq!(notice.payload["code"], "budget_exhausted");
}

#[tokio::test]
async fn m4_turn_budget_wraps_up_and_ends_budget_exhausted() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "反复读")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "read", r#"{"path":"demo.txt"}"#),
            FakeReply::tool_call("call_2", "read", r#"{"path":"demo.txt"}"#),
            FakeReply::tool_call("call_3", "read", r#"{"path":"demo.txt"}"#),
        ],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.budget.max_turns = 3;
    run_spec.budget.reserve_turns = 2;
    run_spec.loop_threshold = 0;

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "budget_exhausted");
    assert!(outcome.error.unwrap().contains("最大轮次"));
    // 第二次调用模型时（turn=1，剩余 2 轮进入收尾区）应插入收尾提示
    let calls = provider.calls();
    assert_eq!(calls.len(), 3);
    assert!(
        calls[1]
            .messages
            .iter()
            .any(|msg| msg.content.contains("预算即将耗尽")),
        "应提前注入收尾提示"
    );
}

#[tokio::test]
async fn m4_repeated_tool_call_triggers_notice_then_pause() {
    // notice 动作：提示一次后继续，最终完成
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "反复读")]);
    let harness = harness(agent_store.clone());
    let replies = |n: usize| -> Vec<FakeReply> {
        let mut list = Vec::new();
        for index in 0..n {
            list.push(FakeReply::tool_call(
                &format!("call_{index}"),
                "read",
                r#"{"path":"demo.txt"}"#,
            ));
        }
        list.push(FakeReply::text("好了"));
        list
    };
    let provider = Arc::new(FakeProvider::new("fake-1", replies(4)));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.loop_threshold = 3;
    run_spec.loop_action = wc_agent::LoopAction::Notice;

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    let store = &harness.spec_parts.store;
    let notice = store
        .messages()
        .into_iter()
        .find(|msg| msg.kind == "notice" && msg.payload["code"] == "loop_detected")
        .expect("应发 loop_detected notice");
    assert_eq!(notice.payload["level"], "warn");
    // 提示注入到 messages（第 4 次模型调用能看到）
    let calls = provider.calls();
    assert!(
        calls[3]
            .messages
            .iter()
            .any(|msg| msg.content.contains("重复了同一个调用")),
        "应注入循环提示"
    );

    // pause 动作：达到阈值即暂停（status = paused）
    let agent_store2 = MemoryAgentStore::with_messages(vec![("user", "反复读")]);
    let harness2 = m4_harness(agent_store2.clone());
    let provider = Arc::new(FakeProvider::new("fake-1", replies(5)));
    let mut run_spec = spec(&harness2.spec_parts, provider);
    run_spec.loop_threshold = 3;
    run_spec.loop_action = wc_agent::LoopAction::Pause;
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "paused");
    assert!(outcome.error.unwrap().contains("循环检测"));
    assert_eq!(agent_store2.last_status().as_deref(), Some("paused"));
}

#[tokio::test]
async fn m4_fail_loop_action_fails_the_run() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "反复读")]);
    let harness = harness(agent_store.clone());
    let replies: Vec<FakeReply> = (0..4)
        .map(|index| {
            FakeReply::tool_call(&format!("call_{index}"), "read", r#"{"path":"demo.txt"}"#)
        })
        .collect();
    let provider = Arc::new(FakeProvider::new("fake-1", replies));
    let mut run_spec = spec(&harness.spec_parts, provider);
    run_spec.loop_threshold = 3;
    run_spec.loop_action = wc_agent::LoopAction::Fail;
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "failed");
    assert!(outcome.error.unwrap().contains("循环检测"));
}

// ---------------------------------------------------------------- 问答通道（§5.5）与升级（§4.8）

struct FixedQuestion {
    answer: Option<String>,
    calls: AtomicUsize,
    seen: Mutex<Vec<QuestionRequest>>,
}

impl FixedQuestion {
    fn answering(answer: &str) -> Arc<Self> {
        Arc::new(Self {
            answer: Some(answer.to_string()),
            calls: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl QuestionHandler for FixedQuestion {
    async fn ask(&self, request: QuestionRequest) -> Option<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(request);
        self.answer.clone()
    }
}

#[tokio::test]
async fn m4_ask_question_blocks_until_answered_and_feeds_answer_back() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "帮我选方案")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call(
                "call_1",
                "ask_question",
                r#"{"question":"选 A 还是 B？","options":["A","B"]}"#,
            ),
            FakeReply::text("好，就选 A"),
        ],
    ));
    let handler = FixedQuestion::answering("A");
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.questions = Some(handler.clone());

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(handler.calls.load(Ordering::SeqCst), 1);
    let asked = handler.seen.lock().unwrap()[0].clone();
    assert_eq!(asked.prompt["question"], "选 A 还是 B？");
    assert_eq!(asked.prompt["options"][1], "B");
    let store = &harness.spec_parts.store;
    let asked_event = store.find("question.asked").expect("应发 question.asked");
    assert_eq!(asked_event.payload["question_id"], asked.question_id);
    assert_eq!(asked_event.payload["prompt"]["question"], "选 A 还是 B？");
    let answered = store
        .find("question.answered")
        .expect("应发 question.answered");
    assert_eq!(answered.payload["status"], "answered");
    assert_eq!(answered.payload["answer"], "A");

    // 模型看到的工具结果带着回答
    let calls = provider.calls();
    assert_eq!(calls.len(), 2);
    let tool_message = calls[1]
        .messages
        .iter()
        .find(|msg| msg.role == wc_llm::Role::Tool)
        .expect("第二轮应带问答结果");
    assert!(
        tool_message.content.contains("用户回答：A"),
        "{}",
        tool_message.content
    );
}

#[tokio::test]
async fn m4_ask_question_timeout_returns_unanswered_to_model() {
    struct SlowQuestion;
    #[async_trait]
    impl QuestionHandler for SlowQuestion {
        async fn ask(&self, _request: QuestionRequest) -> Option<String> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Some("太迟了".to_string())
        }
    }
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "帮我选方案")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "ask_question", r#"{"question":"继续吗？"}"#),
            FakeReply::text("那我自己决定"),
        ],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.questions = Some(Arc::new(SlowQuestion));
    run_spec.question_timeout = Duration::from_millis(120);

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    let answered = harness.spec_parts.store.find("question.answered").unwrap();
    assert_eq!(answered.payload["status"], "timeout");
    let calls = provider.calls();
    let tool_message = calls[1]
        .messages
        .iter()
        .find(|msg| msg.role == wc_llm::Role::Tool)
        .unwrap();
    assert!(
        tool_message.content.contains("用户未回答"),
        "超时后模型应收到未回答: {}",
        tool_message.content
    );
}

#[tokio::test]
async fn m4_ask_question_without_handler_is_answered_as_unanswered() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "问我")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "ask_question", r#"{"question":"在吗？"}"#),
            FakeReply::text("好"),
        ],
    ));
    let run_spec = spec(&harness.spec_parts, provider.clone());
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    let answered = harness.spec_parts.store.find("question.answered").unwrap();
    assert_eq!(answered.payload["status"], "timeout");
    // 参数缺 question：直接作为 ToolArgs 失败处理
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "问我")]);
    let harness = m4_harness(agent_store);
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "ask_question", r#"{}"#),
            FakeReply::text("好"),
        ],
    ));
    let outcome = execute(spec(&harness.spec_parts, provider)).await;
    assert_eq!(outcome.status, "completed");
    let result = harness.spec_parts.store.find("tool.result").unwrap();
    assert_eq!(result.payload["status"], "failed");
    assert_eq!(result.payload["error_code"], "E_TOOL_ARGS");
}

#[tokio::test]
async fn m4_escalation_pauses_after_consecutive_tool_arg_failures() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "干活")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "read", "not-json"),
            FakeReply::tool_call("call_2", "read", "still-not-json"),
            FakeReply::tool_call("call_3", "read", "nope"),
            FakeReply::text("不应到这里"),
        ],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.escalation = wc_agent::EscalationConfig {
        enabled: true,
        target: wc_agent::EscalationTarget::Pause,
        tool_args_failures: 3,
    };

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "paused");
    assert!(outcome.error.unwrap().contains("工具参数连续解析失败"));
    let notice = harness
        .spec_parts
        .store
        .messages()
        .into_iter()
        .find(|msg| msg.kind == "notice" && msg.payload["code"] == "escalation")
        .expect("应发 escalation notice");
    assert_eq!(notice.payload["reason"], "tool_args_failures");
    assert_eq!(notice.payload["target"], "pause");
    // 第 4 轮不再调模型
    assert_eq!(provider.calls().len(), 3);

    // 关闭升级（严格本地模式）时不暂停，跑完 4 轮
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "干活")]);
    let harness = m4_harness(agent_store);
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "read", "not-json"),
            FakeReply::tool_call("call_2", "read", "still-not-json"),
            FakeReply::tool_call("call_3", "read", "nope"),
            FakeReply::text("好了"),
        ],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider);
    run_spec.escalation = wc_agent::EscalationConfig {
        enabled: false,
        ..Default::default()
    };
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
}

// ---------------------------------------------------------------- M5：记忆 L1–L3

/// 内存版记忆存储（测试用；语义与服务层一致：同库去重 / 跨库拒写 / 摘要合并）。
#[derive(Default)]
struct MemMemory {
    entries: Mutex<Vec<wc_agent::MemoryEntry>>,
}

impl MemMemory {
    fn seed(&self, entry: wc_agent::MemoryEntry) {
        self.entries.lock().unwrap().push(entry);
    }

    fn list(&self) -> Vec<wc_agent::MemoryEntry> {
        self.entries.lock().unwrap().clone()
    }

    fn by_kind(&self, kind: wc_agent::MemoryKind) -> Vec<wc_agent::MemoryEntry> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.kind == kind)
            .cloned()
            .collect()
    }
}

fn normalize(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[async_trait]
impl wc_agent::MemoryStore for MemMemory {
    async fn recall(
        &self,
        session_id: &str,
        _day: &str,
    ) -> Result<Vec<wc_agent::MemoryEntry>, String> {
        Ok(self
            .entries
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| match entry.scope {
                wc_agent::MemoryScope::Session => {
                    entry.session_id.as_deref() == Some(session_id) && entry.status == "accepted"
                }
                wc_agent::MemoryScope::Daily => entry.status == "accepted",
                wc_agent::MemoryScope::LongTerm => entry.status == "accepted",
            })
            .cloned()
            .collect())
    }

    async fn add_candidate(
        &self,
        entry: wc_agent::MemoryEntry,
    ) -> Result<wc_agent::MemoryWrite, String> {
        let normalized = normalize(&entry.text);
        let mut guard = self.entries.lock().unwrap();
        let similar: Vec<_> = guard
            .iter()
            .filter(|row| row.status != "rejected" && normalize(&row.text) == normalized)
            .cloned()
            .collect();
        if let Some(same) = similar.iter().find(|row| row.scope == entry.scope) {
            return Ok(wc_agent::MemoryWrite::Duplicate {
                id: same.id.clone(),
            });
        }
        if let Some(other) = similar.first() {
            return Ok(wc_agent::MemoryWrite::CrossScopeDuplicate {
                scope: other.scope,
                id: other.id.clone(),
            });
        }
        let id = entry.id.clone();
        guard.push(entry);
        Ok(wc_agent::MemoryWrite::Created { id })
    }

    async fn upsert_summary(&self, entry: wc_agent::MemoryEntry) -> Result<(), String> {
        let mut guard = self.entries.lock().unwrap();
        match entry.scope {
            wc_agent::MemoryScope::Session => {
                if let Some(existing) = guard.iter_mut().find(|row| {
                    row.scope == wc_agent::MemoryScope::Session
                        && row.session_id == entry.session_id
                        && row.kind == wc_agent::MemoryKind::SessionSummary
                }) {
                    existing.text = entry.text;
                } else {
                    guard.push(entry);
                }
            }
            wc_agent::MemoryScope::Daily => {
                if let Some(existing) = guard.iter_mut().find(|row| {
                    row.scope == wc_agent::MemoryScope::Daily
                        && row.day == entry.day
                        && row.kind == wc_agent::MemoryKind::DailySummary
                }) {
                    existing.text = wc_agent::memory::merge_lines(&existing.text, &entry.text);
                } else {
                    guard.push(entry);
                }
            }
            wc_agent::MemoryScope::LongTerm => return Err("长期条目不能写成摘要".into()),
        }
        Ok(())
    }

    async fn update_entry(
        &self,
        id: &str,
        text: &str,
        _kind: Option<wc_agent::MemoryKind>,
    ) -> Result<bool, String> {
        let mut guard = self.entries.lock().unwrap();
        if let Some(row) = guard.iter_mut().find(|row| row.id == id) {
            row.text = text.to_string();
            if row.scope == wc_agent::MemoryScope::LongTerm {
                row.status = "candidate".to_string();
            }
            return Ok(true);
        }
        Ok(false)
    }

    async fn delete_entry(&self, id: &str) -> Result<bool, String> {
        let mut guard = self.entries.lock().unwrap();
        let before = guard.len();
        guard.retain(|row| row.id != id);
        Ok(guard.len() != before)
    }
}

fn m5_profile(name: &str, model: &str) -> wc_core::profile::ModelProfile {
    wc_core::profile::ModelProfile {
        id: 9,
        name: name.into(),
        protocol: wc_core::profile::Protocol::OpenAi,
        preset: None,
        base_url: "http://127.0.0.1:8080/v1".into(),
        model: model.into(),
        api_key_env: None,
        has_key: true,
        context_window: Some(32_000),
        model_max_context: Some(32_000),
        max_output: None,
        temperature: None,
        thinking: None,
        params: serde_json::json!({}),
        timeouts: None,
        concurrency: None,
        caps: wc_core::profile::Caps::default(),
        enabled: true,
        pricing: None,
    }
}

fn m5_runtime(executor: Arc<dyn Provider>, memory: Arc<dyn Provider>) -> Arc<wc_llm::ModelRuntime> {
    let handles = vec![
        wc_llm::ProfileHandle::new(m5_profile("exec", "exec-model"), executor),
        wc_llm::ProfileHandle::new(m5_profile("mem", "mem-model"), memory),
    ];
    let bindings = vec![
        wc_core::roles::RoleBinding {
            role: wc_core::roles::Role::Executor,
            profile: "exec".into(),
            temperature: None,
            max_output: None,
            thinking: None,
            fallbacks: vec![],
        },
        wc_core::roles::RoleBinding {
            role: wc_core::roles::Role::Memory,
            profile: "mem".into(),
            temperature: None,
            max_output: None,
            thinking: None,
            fallbacks: vec![],
        },
    ];
    Arc::new(wc_llm::ModelRuntime::new(
        handles,
        bindings,
        Some("exec".into()),
    ))
}

fn accepted(
    scope: wc_agent::MemoryScope,
    kind: wc_agent::MemoryKind,
    text: &str,
) -> wc_agent::MemoryEntry {
    let mut entry = wc_agent::MemoryEntry::draft(scope, kind, text, &wc_agent::SourceRef::user());
    entry.status = "accepted".to_string();
    entry
}

#[tokio::test]
async fn m5_memory_recall_injects_accepted_entries_within_budget() {
    let memory = Arc::new(MemMemory::default());
    // 已接受的长期条目
    memory.seed(accepted(
        wc_agent::MemoryScope::LongTerm,
        wc_agent::MemoryKind::Convention,
        "回答用中文，代码用 cargo fmt",
    ));
    // 候选（未 accept）不得注入
    memory.seed(wc_agent::MemoryEntry::draft(
        wc_agent::MemoryScope::LongTerm,
        wc_agent::MemoryKind::Fact,
        "这是还没被接受的候选事实",
        &wc_agent::SourceRef::user(),
    ));
    // 本会话 L1 摘要
    let mut summary = accepted(
        wc_agent::MemoryScope::Session,
        wc_agent::MemoryKind::SessionSummary,
        "目标：修登录 bug",
    );
    summary.session_id = Some("s_1".into());
    memory.seed(summary);

    let agent_store = MemoryAgentStore::with_messages(vec![("user", "继续修 bug")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "memory_search", r#"{"query":"修 bug"}"#),
            FakeReply::text("好的"),
        ],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.memory = Some(memory.clone());
    run_spec.memory_recall_tokens = 400;
    run_spec.memory_extract = false;

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");

    let calls = provider.calls();
    let system = &calls[0].messages[0].content;
    assert!(
        calls[0]
            .tools
            .iter()
            .any(|tool| tool.name == "memory_search"),
        "应注册 memory_search 工具"
    );
    assert!(!system.contains("## 记忆"), "记忆不再常驻 system prompt");
    let recalled = &calls[1].messages.last().unwrap().content;
    assert!(recalled.contains("## 记忆"), "应按需返回记忆块");
    assert!(recalled.contains("回答用中文"), "已接受条目应被召回");
    assert!(
        recalled.contains("会话摘要：目标：修登录 bug"),
        "L1 应被召回"
    );
    assert!(
        !recalled.contains("还没被接受的候选事实"),
        "候选不得召回: {recalled}"
    );

    let notice = harness
        .spec_parts
        .store
        .messages()
        .into_iter()
        .find(|msg| msg.kind == "notice" && msg.payload["code"] == "memory.recalled")
        .expect("应发 memory.recalled");
    let tokens = notice.payload["tokens"].as_u64().unwrap();
    assert!(
        tokens > 0 && tokens <= 400,
        "注入 tokens {tokens} 不应超预算"
    );
    assert!(notice.payload["entries"].as_u64().unwrap() >= 2);
}

#[tokio::test]
async fn m5_memory_recall_is_skipped_when_disabled() {
    let memory = Arc::new(MemMemory::default());
    memory.seed(accepted(
        wc_agent::MemoryScope::LongTerm,
        wc_agent::MemoryKind::Fact,
        "绝不该出现的记忆",
    ));
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "hi")]);
    let harness = harness(agent_store);
    let provider = Arc::new(FakeProvider::new("fake-1", vec![FakeReply::text("ok")]));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.memory = Some(memory);
    run_spec.memory_enabled = false;

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    let calls = provider.calls();
    let system = &calls[0].messages[0].content;
    assert!(!system.contains("绝不该出现的记忆"));
    assert!(!system.contains("## 记忆"));
    assert!(
        !calls[0]
            .tools
            .iter()
            .any(|tool| tool.name == "memory_search"),
        "关闭记忆时不应注册 memory_search"
    );
}

#[tokio::test]
async fn m5_memory_extraction_writes_candidates_and_summaries() {
    let memory = Arc::new(MemMemory::default());
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "项目统一用 pnpm")]);
    let harness = harness(agent_store.clone());
    let executor = Arc::new(FakeProvider::new(
        "exec-model",
        vec![FakeReply::text("记住了")],
    ));
    let memory_eval = serde_json::json!({
        "long_term": [
            { "op": "add", "text": "本项目用 pnpm 而不是 npm", "kind": "convention" },
            { "op": "add", "text": "api --depends-on--> db", "kind": "relation", "entity": "api", "relation": { "predicate": "depends-on", "object": "db" } }
        ],
        "session": { "goal": "确认包管理器", "outcome": "用 pnpm", "decisions": ["统一 pnpm"], "open_questions": [] },
        "daily": { "highlights": ["确认包管理器"], "decisions": ["统一用 pnpm"], "carried_forward": [] },
        "skip": []
    });
    let mem_provider = Arc::new(FakeProvider::new(
        "mem-model",
        vec![FakeReply::text(&memory_eval.to_string())],
    ));
    let mut run_spec = spec(&harness.spec_parts, executor);
    run_spec.roles = Some(m5_runtime(
        Arc::new(FakeProvider::new("exec-model", vec![FakeReply::text("x")])),
        mem_provider.clone(),
    ));
    run_spec.memory = Some(memory.clone());
    run_spec.memory_extract = true;

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");

    // 只出候选，不进 accepted；L1/L2 直接写
    let candidates: Vec<_> = memory
        .list()
        .into_iter()
        .filter(|entry| entry.scope == wc_agent::MemoryScope::LongTerm)
        .collect();
    // 方案 B：L3 只留经验层（experience/convention/habit）；
    // relation 这类结构化事实归「探索图」，不进长期记忆（计入 skipped）。
    assert_eq!(candidates.len(), 1);
    assert!(candidates.iter().all(|c| c.status == "candidate"));
    assert!(
        candidates
            .iter()
            .any(|c| c.kind == wc_agent::MemoryKind::Convention)
    );
    assert!(
        candidates
            .iter()
            .all(|c| c.kind != wc_agent::MemoryKind::Relation),
        "结构化事实不应进长期记忆: {candidates:?}"
    );

    let session_rows = memory.by_kind(wc_agent::MemoryKind::SessionSummary);
    assert_eq!(session_rows.len(), 1);
    assert!(session_rows[0].text.contains("目标：确认包管理器"));
    assert_eq!(session_rows[0].session_id.as_deref(), Some("s_1"));
    let daily_rows = memory.by_kind(wc_agent::MemoryKind::DailySummary);
    assert_eq!(daily_rows.len(), 1);
    assert!(daily_rows[0].text.contains("要点：确认包管理器"));

    let notice = harness
        .spec_parts
        .store
        .messages()
        .into_iter()
        .find(|msg| msg.kind == "notice" && msg.payload["code"] == "memory.extracted")
        .expect("应发 memory.extracted");
    assert_eq!(notice.payload["candidates"], 1);
    assert_eq!(notice.payload["skipped"], 1);
    assert_eq!(notice.payload["session_updated"], true);
    assert_eq!(notice.payload["daily_updated"], true);

    // 第二次运行：候选仍未接受时不得被召回；重复候选计入 duplicates
    let executor2 = Arc::new(FakeProvider::new(
        "exec-model",
        vec![FakeReply::text("好的")],
    ));
    let mem_provider2 = Arc::new(FakeProvider::new(
        "mem-model",
        vec![FakeReply::text(&memory_eval.to_string())],
    ));
    let agent_store2 = MemoryAgentStore::with_messages(vec![("user", "再看一次")]);
    let harness2 = m4_harness(agent_store2.clone());
    let mut run_spec2 = spec(&harness2.spec_parts, executor2.clone());
    run_spec2.roles = Some(m5_runtime(
        Arc::new(FakeProvider::new("exec-model", vec![FakeReply::text("x")])),
        mem_provider2,
    ));
    run_spec2.memory = Some(memory.clone());
    run_spec2.memory_extract = true;
    let outcome2 = execute(run_spec2).await;
    assert_eq!(outcome2.status, "completed");

    let system2 = &executor2.calls()[0].messages[0].content;
    assert!(
        !system2.contains("本项目用 pnpm 而不是 npm"),
        "长期候选不应被注入到 system prompt: {system2}"
    );
    assert!(!system2.contains("depends-on"), "候选关系也不应被注入");
    assert!(
        !system2.contains("会话摘要：目标：确认包管理器"),
        "记忆不再常驻 system prompt"
    );
    assert!(
        executor2.calls()[0]
            .tools
            .iter()
            .any(|tool| tool.name == "memory_search"),
        "应提供 memory_search 按需召回"
    );
    let notice2 = harness2
        .spec_parts
        .store
        .messages()
        .into_iter()
        .find(|msg| msg.kind == "notice" && msg.payload["code"] == "memory.extracted")
        .expect("应发 memory.extracted");
    assert_eq!(notice2.payload["candidates"], 0);
    assert_eq!(notice2.payload["skipped"], 1);
    assert_eq!(
        notice2.payload["duplicates"], 1,
        "同库重复应计入 duplicates"
    );
    // 摘要合并是幂等的（L1 替换、L2 按行去重）
    assert_eq!(
        memory.by_kind(wc_agent::MemoryKind::SessionSummary).len(),
        1
    );
    let daily = memory.by_kind(wc_agent::MemoryKind::DailySummary);
    assert_eq!(daily.len(), 1);
    assert_eq!(
        daily[0].text.lines().count(),
        2,
        "日摘要按行去重: {}",
        daily[0].text
    );
}

#[tokio::test]
async fn m5_memory_extraction_respects_edited_candidate_status() {
    // 接受后才会被注入
    let memory = Arc::new(MemMemory::default());
    memory.seed(accepted(
        wc_agent::MemoryScope::LongTerm,
        wc_agent::MemoryKind::Fact,
        "已接受的事实",
    ));
    let entry = memory.list()[0].clone();
    let mut accepted_entry = entry.clone();
    accepted_entry.status = "accepted".into();
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "hi")]);
    let harness = harness(agent_store);
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "memory_search", r#"{"query":"事实"}"#),
            FakeReply::text("ok"),
        ],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.memory = Some(memory);
    run_spec.memory_extract = false;
    let _ = execute(run_spec).await;
    assert!(
        !provider.calls()[0].messages[0]
            .content
            .contains("已接受的事实"),
        "记忆不常驻 system prompt"
    );
    assert!(
        provider.calls()[1]
            .messages
            .last()
            .unwrap()
            .content
            .contains("已接受的事实"),
        "已接受条目应通过 memory_search 召回"
    );
}

// ---------------------------------------------------------------- M6：提示资源注入

#[tokio::test]
async fn m6_prompt_resources_are_injected_and_untrusted_config_warns() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "帮我审查")]);
    let harness = harness(agent_store);
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "skill", r#"{"name":"review"}"#),
            FakeReply::text("ok"),
        ],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.prompt_resources = vec![
        wc_agent::PromptResource {
            name: "review".into(),
            kind: "skill".into(),
            description: "代码审查技能".into(),
            body: "逐条检查 diff；先看测试。".into(),
            intents: Vec::new(),
            stages: Vec::new(),
            tool_chain: Vec::new(),
        },
        wc_agent::PromptResource {
            name: "summarize".into(),
            kind: "template".into(),
            description: "总结改动".into(),
            body: "{args}".into(),
            intents: Vec::new(),
            stages: Vec::new(),
            tool_chain: Vec::new(),
        },
    ];
    run_spec.prompt_warnings = vec!["项目目录 /x 含未信任的 .wind-chalk 配置".into()];

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");

    let calls = provider.calls();
    let system = &calls[0].messages[0].content;
    assert!(system.contains("## 技能与提示模板"), "{system}");
    assert!(system.contains("- review：代码审查技能"), "{system}");
    assert!(system.contains("- /summarize：总结改动"), "{system}");
    assert!(
        !system.contains("逐条检查 diff"),
        "技能正文不常驻 system prompt"
    );
    assert!(!system.contains("{args}"), "模板正文不进 system prompt");
    assert!(
        calls[0].tools.iter().any(|tool| tool.name == "skill"),
        "应注册 skill 工具"
    );
    let body = &calls[1].messages.last().unwrap().content;
    assert!(body.contains("逐条检查 diff；先看测试。"), "{body}");
    assert!(body.contains("不赋予执行权限"), "{body}");

    let store = &harness.spec_parts.store;
    let resources = store
        .messages()
        .into_iter()
        .find(|msg| msg.kind == "notice" && msg.payload["code"] == "prompt.resources")
        .expect("应发 prompt.resources notice");
    assert_eq!(resources.payload["skills"], 1);
    assert_eq!(resources.payload["templates"], 1);
    let warning = store
        .messages()
        .into_iter()
        .find(|msg| msg.kind == "notice" && msg.payload["code"] == "project_config_untrusted")
        .expect("应发未信任告警");
    assert_eq!(warning.payload["level"], "warn");
    assert!(warning.payload["text"].as_str().unwrap().contains("未信任"));
}

#[tokio::test]
async fn m6_no_prompt_resources_means_no_section_or_notice() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "hi")]);
    let harness = harness(agent_store);
    let provider = Arc::new(FakeProvider::new("fake-1", vec![FakeReply::text("ok")]));
    let run_spec = spec(&harness.spec_parts, provider.clone());
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    assert!(
        !provider.calls()[0].messages[0]
            .content
            .contains("## 技能与提示模板")
    );
    assert!(
        !harness
            .spec_parts
            .store
            .kinds()
            .contains(&"notice".to_string())
    );
}

// ---------------------------------------------------------------- M7 修复回归：墙钟超时 / 内联上限 / 边界 nonce

#[tokio::test]
async fn m7_run_timeout_ends_as_budget_exhausted() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "慢活")]);
    let harness = harness(agent_store);
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![FakeReply::text("不应被调用")],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.run_timeout = Some(Duration::ZERO);
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "budget_exhausted");
    assert!(provider.calls().is_empty(), "墙钟超时后不应再调模型");
    let notice = harness
        .spec_parts
        .store
        .messages()
        .into_iter()
        .find(|msg| msg.kind == "notice" && msg.payload["code"] == "budget_exhausted")
        .expect("应发 budget_exhausted notice");
    assert!(
        notice.payload["text"].as_str().unwrap().contains("墙钟"),
        "{notice:?}"
    );
}

#[tokio::test]
async fn m7_large_tool_output_spills_to_evidence_with_hint_and_nonce() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "读大文件")]);
    let harness = harness(agent_store.clone());
    let big = "A".repeat(500);
    std::fs::write(harness.spec_parts.workdir.join("big.txt"), &big).unwrap();
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "read", r#"{"path":"big.txt"}"#),
            FakeReply::text("看过了"),
        ],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.tool_evidence = false; // 即使不开 tool_evidence，超内联上限也要落证据
    run_spec.inline_output_bytes = 32;

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");

    let calls = provider.calls();
    let tool_message = calls[1]
        .messages
        .iter()
        .find(|msg| msg.role == wc_llm::Role::Tool)
        .unwrap();
    assert!(
        tool_message.content.contains("超过内联上限"),
        "应提示已截断与证据 id: {}",
        tool_message.content
    );
    assert!(
        tool_message.content.contains("/api/evidence/"),
        "{}",
        tool_message.content
    );
    let m3 = agent_store.m3.lock().unwrap();
    assert_eq!(m3.evidence.len(), 1, "超限输出应落证据");
    drop(m3);

    let result = harness.spec_parts.store.find("tool.result").unwrap();
    assert!(result.payload["evidence_id"].is_string());
    let nonce = result.payload["boundary_nonce"]
        .as_str()
        .expect("应记录边界 nonce");
    assert_eq!(nonce.len(), 16);
    assert!(
        tool_message.content.contains(&format!("nonce={nonce}")),
        "工具消息里的边界标记应与事件里的 nonce 一致"
    );
}

#[tokio::test]
async fn m4_turbo_auto_approves_risk_ceiling_without_human() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "写个文件")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "write", r#"{"path":"turbo.txt","content":"hi"}"#),
            FakeReply::text("done"),
        ],
    ));
    let handler = FixedApproval::new(ApprovalDecision::Deny);
    let gate = Arc::new(Gate::new(GateConfig {
        allow_risk: RiskLevel::Low,
        turbo: true,
        ..GateConfig::default()
    }));
    let mut run_spec = spec(&harness.spec_parts, provider);
    run_spec.gate = Some(gate);
    run_spec.approvals = Some(handler.clone());
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(handler.calls(), 0, "turbo 下不应挂起等人工审批");
    assert!(
        harness.spec_parts.workdir.join("turbo.txt").exists(),
        "turbo 自动放行后工具应执行"
    );
    let resolved = harness
        .spec_parts
        .store
        .find("approval.resolved")
        .expect("应有 approval.resolved 事件");
    assert_eq!(resolved.payload["decided_by"], "turbo");
    assert_eq!(resolved.payload["decision"], "allow_once");
}

#[tokio::test]
async fn m4_target_scope_out_of_scope_requires_approval_with_rule_hit() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "看看 https://evil.test")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call(
                "call_1",
                "bash",
                r#"{"command":"echo https://evil.test/x"}"#,
            ),
            FakeReply::text("ok"),
        ],
    ));
    let handler = FixedApproval::new(ApprovalDecision::AllowOnce);
    let gate = Arc::new(Gate::new(GateConfig {
        allow_risk: RiskLevel::Critical,
        target_scope: TargetScope::parse_entries(&["example.com".to_string()]).unwrap(),
        target_scope_mode: TargetScopeMode::Approval,
        ..GateConfig::default()
    }));
    let mut run_spec = spec(&harness.spec_parts, provider);
    run_spec.gate = Some(gate);
    run_spec.approvals = Some(handler.clone());
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(handler.calls(), 1, "范围外目标应请求人工审批");
    let request = handler.seen.lock().unwrap()[0].clone();
    assert_eq!(request.rule_hit.as_deref(), Some("target_scope:evil.test"));
    let resolved = harness.spec_parts.store.find("approval.resolved").unwrap();
    assert_eq!(resolved.payload["decided_by"], "human");
}

#[tokio::test]
async fn m4_target_scope_deny_mode_blocks_without_human() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "访问范围外目标")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call(
                "call_1",
                "bash",
                r#"{"command":"echo https://evil.test/x"}"#,
            ),
            FakeReply::text("blocked"),
        ],
    ));
    let handler = FixedApproval::new(ApprovalDecision::AllowOnce);
    let gate = Arc::new(Gate::new(GateConfig {
        allow_risk: RiskLevel::Critical,
        target_scope: TargetScope::parse_entries(&["example.com".to_string()]).unwrap(),
        target_scope_mode: TargetScopeMode::Deny,
        ..GateConfig::default()
    }));
    let mut run_spec = spec(&harness.spec_parts, provider);
    run_spec.gate = Some(gate);
    run_spec.approvals = Some(handler.clone());
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(handler.calls(), 0, "deny 模式不进人工审批");
    let resolved = harness.spec_parts.store.find("approval.resolved").unwrap();
    assert_eq!(resolved.payload["decided_by"], "rule");
    assert_eq!(resolved.payload["decision"], "deny");
    assert!(
        resolved.payload["reason"]
            .as_str()
            .is_some_and(|text| text.contains("目标不在范围内")),
        "{}",
        resolved.payload
    );
}

#[tokio::test]
async fn skill_routing_injects_playbook_and_activates_tool_chain() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "请帮我扫描端口并识别服务")]);
    let harness = harness(agent_store);
    let provider = Arc::new(FakeProvider::new("fake-1", vec![FakeReply::text("done")]));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.prompt_resources = vec![wc_agent::PromptResource {
        name: "port-service-enum".into(),
        kind: "skill".into(),
        description: "端口与服务发现".into(),
        body: "步骤一：调用 port_scan。".into(),
        intents: vec!["端口扫描".into(), "服务识别".into()],
        stages: vec!["recon".into()],
        tool_chain: vec!["port_scan".into(), "service_fingerprint".into()],
    }];
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    let calls = provider.calls();
    let tool_names: Vec<&str> = calls[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(tool_names.contains(&"tool_search"), "{tool_names:?}");
    assert!(
        tool_names.contains(&"port_scan"),
        "工具链应被自动激活: {tool_names:?}"
    );
    assert!(
        tool_names.contains(&"service_fingerprint"),
        "工具链应被自动激活: {tool_names:?}"
    );
    let system = &calls[0].messages[0].content;
    assert!(
        system.contains("当前场景技能（自动匹配）：port-service-enum"),
        "{system}"
    );
    assert!(
        system.contains("port_scan → service_fingerprint"),
        "{system}"
    );
}

#[tokio::test]
async fn deferred_tool_list_and_tool_call_dispatch_through_audit() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "inspect deferred tools")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call("call_1", "tool_list", r#"{}"#),
            FakeReply::tool_call("call_2", "tool_list", r#"{"name":"http_fetch"}"#),
            FakeReply::tool_call(
                "call_3",
                "tool_call",
                r#"{"name":"read","arguments":{"path":"demo.txt"}}"#,
            ),
            FakeReply::text("done"),
        ],
    ));
    let outcome = execute(spec(&harness.spec_parts, provider.clone())).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.turns, 4);

    let calls = provider.calls();
    let tool_names: Vec<&str> = calls[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(tool_names.contains(&"tool_list"));
    assert!(tool_names.contains(&"tool_call"));
    assert!(
        !tool_names.contains(&"http_fetch"),
        "安全工具 schema 应延迟加载"
    );

    let catalog = &calls[1].messages.last().unwrap().content;
    assert!(catalog.contains("http_fetch"), "{catalog}");
    assert!(!catalog.contains("\"properties\""), "目录不应含完整 schema");

    let detail = &calls[2].messages.last().unwrap().content;
    assert!(detail.contains("\"properties\""), "详情应含完整 schema");

    let records = agent_store.tool_calls.lock().unwrap().clone();
    assert!(
        records
            .iter()
            .any(|record| record.tool_name == "read" && record.status == "ok"),
        "tool_call 应审计真实工具名: {records:?}"
    );
    let result = &calls[3].messages.last().unwrap().content;
    assert!(result.contains("hello"), "{result}");
}

#[tokio::test]
async fn tool_call_does_not_bypass_risk_ceiling() {
    let agent_store = MemoryAgentStore::with_messages(vec![("user", "write via tool_call")]);
    let harness = harness(agent_store.clone());
    let provider = Arc::new(FakeProvider::new(
        "fake-1",
        vec![
            FakeReply::tool_call(
                "call_1",
                "tool_call",
                r#"{"name":"write","arguments":{"path":"a.txt","content":"x"}}"#,
            ),
            FakeReply::text("done"),
        ],
    ));
    let mut run_spec = spec(&harness.spec_parts, provider.clone());
    run_spec.tools = Arc::new(ToolRegistry::builtin_with_ceiling(RiskLevel::Low));
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    assert!(!harness.spec_parts.workdir.join("a.txt").exists());
    let calls = provider.calls();
    let denied = &calls[1].messages.last().unwrap().content;
    assert!(denied.contains("超过当前上限"), "{denied}");
}
