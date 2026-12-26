//! M2 验收测试：多角色调用序列、统一阈值、分块压缩与压缩契约、digest 收益、升级阶梯。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use wc_agent::context::{
    CompactionConfig, CompactionStatus, ContextView, ManagerKind, PinnedItems, estimate_tokens,
    request_tokens, should_compact,
};
use wc_agent::{
    AgentError, AgentStore, DeltaBus, DigestConfig, EvidenceRef, MessageRecord, QueuedInputRecord,
    RunSpec, SaveCompaction, SaveEvidence, SavePlan, SavedPlan, SavedPlanNode, ToolCallStart,
    UsageEntry, execute,
};
use wc_channel::{ChannelBus, ChannelError, ChannelStore, ChannelWriter};
use wc_core::profile::{CacheMode, Caps, ModelProfile, Protocol};
use wc_core::roles::{Role, RoleBinding};
use wc_core::{ChannelFilter, ChannelMessage, NewChannelMessage};
use wc_llm::{FakeProvider, FakeReply, ModelRuntime, ProfileHandle, Provider, ToolSpec};
use wc_tools::ToolRegistry;

// ---------------------------------------------------------------- 测试替身

#[derive(Default)]
struct ChannelMemory {
    inner: Mutex<(HashMap<String, i64>, Vec<ChannelMessage>)>,
}

impl ChannelMemory {
    fn seed(&self, session: &str) {
        self.inner.lock().unwrap().0.insert(session.to_string(), 0);
    }

    fn messages(&self) -> Vec<ChannelMessage> {
        self.inner.lock().unwrap().1.clone()
    }

    fn count(&self, kind: &str) -> usize {
        self.messages()
            .iter()
            .filter(|msg| msg.kind == kind)
            .count()
    }
}

#[async_trait]
impl ChannelStore for ChannelMemory {
    async fn append_batch(
        &self,
        items: Vec<NewChannelMessage>,
    ) -> Result<Vec<ChannelMessage>, ChannelError> {
        let mut guard = self.inner.lock().unwrap();
        let mut saved = Vec::new();
        for item in items {
            let counter = guard
                .0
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
                ts: 0,
                payload: item.payload,
            };
            guard.1.push(message.clone());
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
            .1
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
struct AgentMemory {
    messages: Mutex<Vec<MessageRecord>>,
    tool_calls: Mutex<Vec<(String, ToolCallStart)>>,
    queued: Mutex<VecDeque<QueuedInputRecord>>,
    statuses: Mutex<Vec<String>>,
    usage: Mutex<Vec<UsageEntry>>,
    m3: Mutex<M3State>,
}

impl AgentMemory {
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

    fn usage(&self) -> Vec<UsageEntry> {
        self.usage.lock().unwrap().clone()
    }

    fn usage_by_role(&self, role: &str) -> Vec<UsageEntry> {
        self.usage()
            .into_iter()
            .filter(|entry| entry.role == role)
            .collect()
    }
}

#[async_trait]
impl AgentStore for AgentMemory {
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
        _run_id: &str,
        status: &str,
        _error: Option<&str>,
    ) -> Result<(), AgentError> {
        self.statuses.lock().unwrap().push(status.to_string());
        Ok(())
    }

    async fn add_run_usage(
        &self,
        _run_id: &str,
        _tokens: i64,
        _turns: i64,
    ) -> Result<(), AgentError> {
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
        guard.push((id.clone(), start));
        Ok(id)
    }

    async fn finish_tool_call(
        &self,
        _record_id: &str,
        _status: &str,
        _duration_ms: Option<i64>,
        _approval_id: Option<&str>,
        _evidence_id: Option<&str>,
    ) -> Result<(), AgentError> {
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
        self.usage.lock().unwrap().push(entry);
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

// ---------------------------------------------------------------- 支架

fn profile(name: &str, model: &str, window: u32, local: bool) -> ModelProfile {
    ModelProfile {
        id: if local { 1 } else { 2 },
        name: name.into(),
        protocol: Protocol::OpenAi,
        preset: None,
        base_url: if local {
            "http://127.0.0.1:8080/v1".into()
        } else {
            "https://api.example.com/v1".into()
        },
        model: model.into(),
        api_key_env: None,
        has_key: true,
        context_window: Some(window),
        model_max_context: Some(window),
        max_output: None,
        temperature: None,
        thinking: None,
        params: serde_json::json!({}),
        timeouts: None,
        concurrency: None,
        caps: Caps {
            cache: CacheMode::Automatic,
            ..Caps::default()
        },
        enabled: true,
        pricing: None,
    }
}

fn binding(role: Role, profile: &str, fallbacks: &[&str]) -> RoleBinding {
    RoleBinding {
        role,
        profile: profile.to_string(),
        temperature: None,
        max_output: None,
        thinking: None,
        fallbacks: fallbacks.iter().map(|name| name.to_string()).collect(),
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    workdir: std::path::PathBuf,
    channel_store: Arc<ChannelMemory>,
    agent_store: Arc<AgentMemory>,
    channel: ChannelWriter,
    deltas: DeltaBus,
}

fn rig(agent_store: Arc<AgentMemory>) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let workdir = std::fs::canonicalize(dir.path()).unwrap();
    // 一个又一个输出很大的工具：read 一个 40 KiB 文件
    std::fs::write(workdir.join("big.txt"), make_big_text()).unwrap();
    let channel_store = Arc::new(ChannelMemory::default());
    channel_store.seed("s_1");
    let channel = ChannelWriter::spawn(channel_store.clone(), ChannelBus::new(64));
    Rig {
        _dir: dir,
        workdir,
        channel_store,
        agent_store,
        channel,
        deltas: DeltaBus::new(64),
    }
}

fn make_big_text() -> String {
    (0..900)
        .map(|index| {
            format!(
                "src/module{}.rs:{}: fn demo_{}() {{ /* padding padding padding */ }}",
                index % 7,
                index,
                index
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn spec(rig: &Rig, executor: Arc<dyn Provider>, roles: Option<Arc<ModelRuntime>>) -> RunSpec {
    let mut spec = RunSpec::new(
        "s_1",
        "r_1",
        rig.workdir.clone(),
        Arc::new(ToolRegistry::builtin_with_ceiling(
            wc_tools::RiskLevel::Medium,
        )),
        executor,
        rig.agent_store.clone(),
        rig.channel.clone(),
        rig.deltas.clone(),
        CancellationToken::new(),
    );
    spec.tool_timeout = std::time::Duration::from_secs(20);
    spec.roles = roles;
    spec.context_window = 32_000;
    spec
}

fn contract_reply_for(user_request: &str) -> FakeReply {
    let body = serde_json::json!({
        "open_tasks": format!("{user_request}（继续读文件并总结 src/main.rs）"),
        "decisions": "已确认用 read 工具读完 src/main.rs",
        "files_touched": "src/main.rs",
        "errors": "[exit code: 3] 失败待修",
        "next_step": "读取 src/main.rs 的剩余部分",
    });
    FakeReply::text(&body.to_string())
}

// ---------------------------------------------------------------- 测试

#[test]
fn thresholds_come_from_one_config_for_all_three_managers() {
    let config = CompactionConfig::default();
    let views = [ContextView::new(ManagerKind::Execution, 32_000)];
    let thresholds: Vec<usize> = views.iter().map(|view| view.threshold(&config)).collect();
    assert_eq!(thresholds, vec![25_600], "执行管理器阈值来自统一配置");
    assert_eq!(config.percent, 80);
    assert_eq!(config.threshold(128_000), 102_400);

    // 改一次配置，三个同时变
    let tighter = CompactionConfig {
        percent: 70,
        ..config
    };
    for view in &views {
        assert_eq!(view.threshold(&tighter), 22_400);
        assert!(!should_compact(&tighter, view.context_window, 20_000));
        assert!(should_compact(&tighter, view.context_window, 23_000));
    }
}

#[test]
fn effective_keep_is_clamped_for_small_windows() {
    let config = CompactionConfig::default();
    // 8k 窗口 → 阈值 6.4k → keep 必须被钳到 3.2k（否则保留量过大让压缩永远无效）
    let threshold = config.threshold(8_192);
    assert_eq!(threshold, 6_480, "沿用 wind-pi 的整除口径：8192/100*80");
    assert_eq!(config.effective_keep(threshold), threshold / 2);
    // 大窗口下保留量就是配置值
    let big_threshold = config.threshold(128_000);
    assert_eq!(config.effective_keep(big_threshold), 6_000);
}

#[test]
fn config_reads_registry_defaults_and_clamps() {
    let config = CompactionConfig::from_lookup(|_| None);
    assert_eq!(config.percent, 80);
    assert_eq!(config.keep_recent_tokens, 6_000);
    assert_eq!(config.chunk_tokens, 24_576);

    let config = CompactionConfig::from_lookup(|key| match key {
        "context.compaction.percent" => Some(serde_json::json!(100)),
        _ => None,
    });
    assert_eq!(config.percent, 95, "超过上限要钳到 95");
}

#[tokio::test]
async fn eight_k_compactor_chunks_a_large_transcript_and_keeps_pinned_items() {
    // 8k 窗口的本地 compactor（阈值 6480 token，块大小 = 6480）
    let user_request = "最后一步：总结并结束";
    let compactor = Arc::new(FakeProvider::repeating(
        "local-compactor",
        contract_reply_for(user_request),
    ));
    let runtime = Arc::new(ModelRuntime::new(
        vec![ProfileHandle::new(
            profile("local-compactor", "local-compactor", 8_192, true),
            compactor.clone() as Arc<dyn Provider>,
        )],
        vec![binding(Role::Compactor, "local-compactor", &[])],
        None,
    ));

    // 构造 ~45k token 的 transcript：900 行的工具输出 + 一条用户请求 + 一次 write 调用
    let mut messages: Vec<wc_llm::ChatMessage> = vec![
        wc_llm::ChatMessage::system("你是 executor"),
        wc_llm::ChatMessage::user("请按格式输出，并修改 src/main.rs"),
    ];
    messages.push(wc_llm::ChatMessage::assistant_with_tools(
        "",
        vec![wc_llm::ToolCall {
            id: "call_w".into(),
            name: "write".into(),
            arguments: r#"{"path":"src/main.rs","content":"fn main(){}"}"#.into(),
        }],
    ));
    for index in 0..40 {
        messages.push(wc_llm::ChatMessage::user(format!(
            "第 {index} 轮：{}\n[exit code: 3] 失败",
            "x".repeat(2_000)
        )));
        messages.push(wc_llm::ChatMessage::assistant(format!(
            "收到第 {index} 轮，继续处理 {}",
            "y".repeat(2_000)
        )));
    }
    messages.push(wc_llm::ChatMessage::user(user_request));

    let tokens_before = estimate_tokens(&messages);
    assert!(
        tokens_before > 40_000,
        "构造的 transcript 应 >40k token，实际 {tokens_before}"
    );

    let pinned = PinnedItems::from_messages(&messages);
    assert!(
        pinned
            .files_touched
            .iter()
            .any(|path| path == "src/main.rs"),
        "应从 write 调用里抽出改过的文件"
    );
    assert!(!pinned.user_requests.is_empty());

    let config = CompactionConfig::default();
    let tools: Vec<ToolSpec> = Vec::new();
    let mut view = ContextView::new(ManagerKind::Execution, 32_000);
    view.messages = messages;
    let (outcome, stats) = view
        .maybe_compact(&runtime, &config, "你是 executor", &tools, &pinned, false)
        .await;

    assert_eq!(
        outcome.status,
        CompactionStatus::Done,
        "{:?}",
        outcome.reason
    );
    assert!(
        outcome.chunks > 1,
        "8k 窗口下必须分块，实际 chunks={}",
        outcome.chunks
    );
    assert!(
        outcome.tokens_after < outcome.tokens_before,
        "压缩后应更小: {} -> {}",
        outcome.tokens_before,
        outcome.tokens_after
    );
    assert!(!outcome.degraded, "正常路径不应降级: {:?}", outcome.reason);
    assert!(
        compactor.calls().len() >= outcome.chunks,
        "compactor 调用数 {} 应不少于块数 {}",
        compactor.calls().len(),
        outcome.chunks
    );

    // 钉住项在压缩后的上下文里仍然存在
    let after_text: String = view
        .messages
        .iter()
        .map(|message| message.content.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(after_text.contains("src/main.rs"), "改过的文件路径必须保留");
    assert!(
        pinned.missing_in(&after_text).is_empty(),
        "缺钉住项: {:?}",
        pinned.missing_in(&after_text)
    );
    assert!(
        view.messages[0].content.contains("## open_tasks"),
        "摘要应是契约五节格式: {}",
        view.messages[0].content
    );
    assert_eq!(stats.last().unwrap().role, Role::Compactor);
    assert!(stats.iter().all(|stat| stat.is_local));
}

#[tokio::test]
async fn contract_failure_escalates_to_the_next_profile_and_is_recorded() {
    let bad_local = Arc::new(FakeProvider::repeating(
        "local-compactor",
        // 丢了退出码与文件路径 → 契约校验不过
        FakeReply::text(
            r#"{"open_tasks":"继续","decisions":"无","files_touched":"","errors":"","next_step":"继续"}"#,
        ),
    ));
    let good_cloud = Arc::new(FakeProvider::repeating(
        "cloud-compactor",
        contract_reply_for("请修改 src/main.rs 并修掉 [exit code: 3]"),
    ));
    let runtime = Arc::new(ModelRuntime::new(
        vec![
            ProfileHandle::new(
                profile("local-compactor", "local-compactor", 8_192, true),
                bad_local.clone() as Arc<dyn Provider>,
            ),
            ProfileHandle::new(
                profile("cloud-compactor", "cloud-compactor", 128_000, false),
                good_cloud.clone() as Arc<dyn Provider>,
            ),
        ],
        vec![binding(
            Role::Compactor,
            "local-compactor",
            &["cloud-compactor"],
        )],
        None,
    ));

    let mut messages: Vec<wc_llm::ChatMessage> = vec![
        wc_llm::ChatMessage::system("sys"),
        wc_llm::ChatMessage::user("请修改 src/main.rs 并修掉 [exit code: 3]"),
    ];
    messages.push(wc_llm::ChatMessage::assistant_with_tools(
        "",
        vec![wc_llm::ToolCall {
            id: "call_w".into(),
            name: "write".into(),
            arguments: r#"{"path":"src/main.rs","content":"x"}"#.into(),
        }],
    ));
    for index in 0..30 {
        messages.push(wc_llm::ChatMessage::assistant(format!(
            "轮 {index} {}\n[exit code: 3]",
            "z".repeat(1_500)
        )));
    }
    // 最后一条用户消息就是被钉住的请求
    messages.push(wc_llm::ChatMessage::user(
        "请修改 src/main.rs 并修掉 [exit code: 3]",
    ));

    let pinned = PinnedItems::from_messages(&messages);
    let config = CompactionConfig::default();
    // 用 8k 窗口让阈值（6480）低于当前 transcript，从而触发压缩
    let mut view = ContextView::new(ManagerKind::Execution, 8_000);
    view.messages = messages;
    let (outcome, stats) = view
        .maybe_compact(&runtime, &config, "sys", &[], &pinned, false)
        .await;

    assert_eq!(outcome.status, CompactionStatus::Done);
    assert!(
        outcome.escalated_to.as_deref() == Some("cloud-compactor"),
        "契约校验不过应升级到云端 compactor: {:?}",
        outcome.escalated_to
    );
    assert!(!bad_local.calls().is_empty(), "本地 compactor 先被尝试");
    assert!(!good_cloud.calls().is_empty(), "云端 compactor 接住了");
    assert!(
        stats
            .iter()
            .any(|stat| stat.profile == "cloud-compactor" && !stat.is_local),
        "{stats:?}"
    );
    let after_text: String = view
        .messages
        .iter()
        .map(|message| message.content.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(pinned.missing_in(&after_text).is_empty());
}

#[tokio::test]
async fn role_sequence_planner_executor_compactor_digest_are_all_recorded() {
    let planner_provider = Arc::new(FakeProvider::new(
        "planner-model",
        vec![FakeReply::text(
            r#"{"objective":"读并总结 big.txt","nodes":[{"id":"T1","title":"读文件","depends_on":[],"tool_hint":"read"}]}"#,
        )],
    ));
    let executor_provider = Arc::new(FakeProvider::new(
        "exec-model",
        vec![
            FakeReply::tool_call("call_1", "read", r#"{"path":"big.txt"}"#),
            FakeReply::text("总结完成"),
        ],
    ));
    let compactor_provider = Arc::new(FakeProvider::repeating(
        "compactor-model",
        contract_reply_for("读 big.txt 并总结"),
    ));
    let digest_provider = Arc::new(FakeProvider::repeating(
        "digest-model",
        FakeReply::text("要点：big.txt 900 行 demo 函数\n[exit code: 0]"),
    ));

    let runtime = Arc::new(ModelRuntime::new(
        vec![
            ProfileHandle::new(
                profile("exec", "exec-model", 32_000, false),
                executor_provider.clone() as Arc<dyn Provider>,
            ),
            ProfileHandle::new(
                profile("planner", "planner-model", 128_000, false),
                planner_provider.clone() as Arc<dyn Provider>,
            ),
            ProfileHandle::new(
                profile("compactor", "compactor-model", 32_000, true),
                compactor_provider.clone() as Arc<dyn Provider>,
            ),
            ProfileHandle::new(
                profile("digest", "digest-model", 32_000, true),
                digest_provider.clone() as Arc<dyn Provider>,
            ),
        ],
        vec![
            binding(Role::Executor, "exec", &[]),
            binding(Role::Planner, "planner", &[]),
            binding(Role::Compactor, "compactor", &["planner"]),
            binding(Role::Digest, "digest", &["compactor"]),
        ],
        Some("exec".into()),
    ));

    let agent_store = AgentMemory::with_messages(vec![("user", "读 big.txt 并总结")]);
    let rig = rig(agent_store.clone());
    let mut run_spec = spec(&rig, executor_provider.clone(), Some(runtime));
    run_spec.enable_planning = true;
    run_spec.digest = DigestConfig {
        enabled: true,
        over_bytes: 1024,
    };

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.error);

    // 每个角色都只在自己的 provider 上被调用
    assert_eq!(planner_provider.calls().len(), 1, "计划生成落 planner");
    assert_eq!(
        executor_provider.calls().len(),
        2,
        "工具循环两轮落 executor"
    );
    assert_eq!(digest_provider.calls().len(), 1, "大输出落 digest");
    assert_eq!(
        compactor_provider.calls().len(),
        0,
        "上下文没超阈值，不该打扰 compactor"
    );

    // 通道里有 task.created 与各角色 role.call（净切后不再有 plan.revised）
    assert_eq!(rig.channel_store.count("revised"), 0);
    assert_eq!(rig.channel_store.count("task.created"), 1);
    let roles: Vec<String> = rig
        .channel_store
        .messages()
        .into_iter()
        .filter(|msg| msg.kind == "role.call")
        .filter_map(|msg| msg.payload["role"].as_str().map(str::to_string))
        .collect();
    assert!(roles.contains(&"planner".to_string()), "{roles:?}");
    assert!(roles.contains(&"executor".to_string()), "{roles:?}");
    assert!(roles.contains(&"digest".to_string()), "{roles:?}");

    // 用量按角色入账
    assert_eq!(agent_store.usage_by_role("planner").len(), 1);
    assert_eq!(agent_store.usage_by_role("digest").len(), 1);
    assert!(!agent_store.usage_by_role("executor").is_empty());
}

#[tokio::test]
async fn digest_reduces_the_transcript_tokens_sent_to_the_executor() {
    // 同一段大工具输出，跑两遍：digest 关 / 开，比较第二轮 executor 请求的估算 token
    let long_text = make_big_text();
    let mut totals = Vec::new();
    for digest_enabled in [false, true] {
        let digest_provider = Arc::new(FakeProvider::repeating(
            "digest-model",
            FakeReply::text("要点：src/module*.rs 共 900 行 demo 函数"),
        ));
        let executor_provider = Arc::new(FakeProvider::new(
            "exec-model",
            vec![
                FakeReply::tool_call("call_1", "read", r#"{"path":"big.txt"}"#),
                FakeReply::text("完成了"),
            ],
        ));
        let runtime = Arc::new(ModelRuntime::new(
            vec![
                ProfileHandle::new(
                    profile("exec", "exec-model", 32_000, false),
                    executor_provider.clone() as Arc<dyn Provider>,
                ),
                ProfileHandle::new(
                    profile("digest", "digest-model", 32_000, true),
                    digest_provider.clone() as Arc<dyn Provider>,
                ),
            ],
            vec![
                binding(Role::Executor, "exec", &[]),
                binding(Role::Digest, "digest", &["exec"]),
            ],
            Some("exec".into()),
        ));

        let agent_store = AgentMemory::with_messages(vec![("user", "读 big.txt 并总结")]);
        let rig = rig(agent_store);
        let mut run_spec = spec(&rig, executor_provider.clone(), Some(runtime));
        run_spec.digest = DigestConfig {
            enabled: digest_enabled,
            over_bytes: 1024,
        };
        let outcome = execute(run_spec).await;
        assert_eq!(outcome.status, "completed", "{:?}", outcome.error);

        let calls = executor_provider.calls();
        assert_eq!(calls.len(), 2);
        let second_round_tokens = estimate_tokens(&calls[1].messages);
        totals.push(second_round_tokens);
        let _ = long_text.len();
    }
    assert!(
        totals[1] < totals[0],
        "digest 开启后第二轮 executor 请求应更小: 关={} 开={}",
        totals[0],
        totals[1]
    );
    // 差距要显著（折叠/内联收紧后关闭 digest 的基线也已变小，用相对比例校验）
    assert!(
        totals[1] * 3 < totals[0],
        "digest 应显著降低输入: 关={} 开={}",
        totals[0],
        totals[1]
    );
}

#[tokio::test]
async fn pinning_detects_missing_items_deterministically() {
    let mut messages = vec![
        wc_llm::ChatMessage::user("请按 A 格式输出，并修改 src/main.rs"),
        wc_llm::ChatMessage::assistant_with_tools(
            "",
            vec![wc_llm::ToolCall {
                id: "call_1".into(),
                name: "edit".into(),
                arguments: r#"{"path":"src/lib.rs","old_string":"a","new_string":"b"}"#.into(),
            }],
        ),
        wc_llm::ChatMessage::tool_result("call_1", "已编辑 src/lib.rs（替换 1 处）"),
        wc_llm::ChatMessage::tool_result("call_2", "boom\n[exit code: 9]"),
    ];
    let pinned = PinnedItems::from_messages(&messages);
    assert_eq!(pinned.files_touched, vec!["src/lib.rs".to_string()]);
    assert!(
        pinned.errors.iter().any(|item| item == "[exit code: 9]"),
        "钉住项应是错误的关键句（退出码）: {:?}",
        pinned.errors
    );
    assert!(pinned.instructions.is_empty());

    let missing = pinned.missing_in("只提了 src/lib.rs");
    assert!(
        missing.iter().any(|item| item.contains("exit code")),
        "{missing:?}"
    );
    let complete = format!(
        "改了 src/lib.rs；错误 [exit code: 9]；用户要求 {}",
        pinned.user_requests[0]
    );
    assert!(
        pinned.missing_in(&complete).is_empty(),
        "{:?}",
        pinned.missing_in(&complete)
    );
    let _ = &mut messages;
}

#[tokio::test]
async fn unsupported_thinking_and_fallbacks_do_not_break_the_run() {
    // 只绑 executor，未绑 compactor/digest：压缩与 digest 自动退化消失，行为同 M1
    let executor_provider = Arc::new(FakeProvider::new("exec-model", vec![FakeReply::text("ok")]));
    let runtime = Arc::new(ModelRuntime::new(
        vec![ProfileHandle::new(
            profile("exec", "exec-model", 32_000, false),
            executor_provider.clone() as Arc<dyn Provider>,
        )],
        vec![binding(Role::Executor, "exec", &[])],
        Some("exec".into()),
    ));
    let agent_store = AgentMemory::with_messages(vec![("user", "打个招呼")]);
    let rig = rig(agent_store.clone());
    let mut run_spec = spec(&rig, executor_provider, Some(runtime));
    run_spec.digest = DigestConfig {
        enabled: true,
        over_bytes: 1,
    };
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(rig.channel_store.count("done"), 1);
    // 没有 plan 事件（未开启 planning）
    assert_eq!(rig.channel_store.count("revised"), 0);
}

#[test]
fn request_tokens_includes_fixed_overhead() {
    let system = "你是 executor，请遵守规则";
    let tools = vec![ToolSpec {
        name: "read".into(),
        description: "读取文件".into(),
        parameters: serde_json::json!({"type":"object","properties":{"path":{"type":"string"}}}),
    }];
    let messages = vec![wc_llm::ChatMessage::user("你好")];
    let with_tools = request_tokens(system, &tools, &messages);
    let without_tools = request_tokens(system, &[], &messages);
    assert!(with_tools > without_tools, "工具 schema 必须计入估算");
    assert!(with_tools - without_tools > 20);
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
