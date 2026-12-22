//! M3 验收测试：计划-执行-验收-证据闭环、检查点恢复、三管理器压缩事件、judge 证据约束。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use wc_agent::plan::{Acceptance, NodeKind};
use wc_agent::{
    AgentError, AgentStore, DeltaBus, EvidenceRef, MessageRecord, QueuedInputRecord, RunSpec,
    SaveCompaction, SaveEvaluation, SaveEvidence, SavePlan, SavePlanNode, SavePlanRevision,
    SavedPlan, SavedPlanNode, ToolCallRecord, UsageEntry, execute,
};
use wc_channel::{ChannelBus, ChannelError, ChannelStore, ChannelWriter};
use wc_core::profile::{CacheMode, Caps, ModelProfile, Protocol};
use wc_core::roles::{Role, RoleBinding};
use wc_core::{ChannelFilter, ChannelMessage, NewChannelMessage};
use wc_llm::{FakeProvider, FakeReply, ModelRuntime, ProfileHandle, Provider};
use wc_tools::{RiskLevel, ToolRegistry};

// ---------------------------------------------------------------- 替身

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

    fn kinds(&self) -> Vec<String> {
        self.messages().into_iter().map(|msg| msg.kind).collect()
    }

    fn count(&self, kind: &str) -> usize {
        self.kinds().iter().filter(|item| *item == kind).count()
    }

    fn with_kind(&self, kind: &str) -> Vec<ChannelMessage> {
        self.messages()
            .into_iter()
            .filter(|msg| msg.kind == kind)
            .collect()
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
        _s: &str,
        _c: &str,
        _f: &ChannelFilter,
        _l: usize,
    ) -> Result<Vec<ChannelMessage>, ChannelError> {
        Ok(Vec::new())
    }

    async fn cursor(&self, _s: &str, _c: &str) -> Result<i64, ChannelError> {
        Ok(0)
    }
}

type NodeState = (String, Option<String>, i64);

#[derive(Default)]
struct AgentMemory {
    messages: Mutex<Vec<MessageRecord>>,
    tool_calls: Mutex<Vec<ToolCallRecord>>,
    usage: Mutex<Vec<UsageEntry>>,
    statuses: Mutex<Vec<(String, String)>>,
    plans: Mutex<HashMap<String, SavePlan>>,
    node_state: Mutex<HashMap<(String, String), NodeState>>,
    plan_status: Mutex<HashMap<String, (String, i64)>>,
    evidence: Mutex<Vec<SaveEvidence>>,
    evidence_ids: Mutex<Vec<(String, String)>>,
    evidence_counter: Mutex<u32>,
    evaluations: Mutex<Vec<SaveEvaluation>>,
    compactions: Mutex<Vec<SaveCompaction>>,
    checkpoints: Mutex<HashMap<String, String>>,
    revisions: Mutex<Vec<SavePlanRevision>>,
}

impl AgentMemory {
    /// 预置一条真实证据（用于让 judge 有证据可引用，从而测试编造引用被拒）。
    fn seed_evidence(self: &Arc<Self>, run_id: &str, id: &str) {
        self.evidence_ids
            .lock()
            .unwrap()
            .push((id.to_string(), run_id.to_string()));
    }

    fn with_user(text: &str) -> Arc<Self> {
        let store = Arc::new(Self::default());
        store.messages.lock().unwrap().push(MessageRecord {
            id: 1,
            channel_seq: 1,
            role: "user".into(),
            content_json: serde_json::json!({ "text": text }).to_string(),
            provider: None,
            model: None,
            agent_role: None,
        });
        store
    }

    fn status(&self) -> Option<String> {
        self.statuses.lock().unwrap().last().map(|(_, s)| s.clone())
    }

    fn plans(&self) -> Vec<SavePlan> {
        self.plans.lock().unwrap().values().cloned().collect()
    }

    fn node(&self, plan_id: &str, key: &str) -> Option<(String, Option<String>, i64)> {
        self.node_state
            .lock()
            .unwrap()
            .get(&(plan_id.to_string(), key.to_string()))
            .cloned()
    }

    fn evaluations(&self) -> Vec<SaveEvaluation> {
        self.evaluations.lock().unwrap().clone()
    }

    fn revisions(&self) -> Vec<SavePlanRevision> {
        self.revisions.lock().unwrap().clone()
    }

    fn compactions(&self) -> Vec<SaveCompaction> {
        self.compactions.lock().unwrap().clone()
    }

    fn evidence(&self) -> Vec<SaveEvidence> {
        self.evidence.lock().unwrap().clone()
    }

    fn checkpoints(&self) -> HashMap<String, String> {
        self.checkpoints.lock().unwrap().clone()
    }
}

#[async_trait]
impl AgentStore for AgentMemory {
    async fn history(&self, _s: &str, limit: usize) -> Result<Vec<MessageRecord>, AgentError> {
        let guard = self.messages.lock().unwrap();
        let skip = guard.len().saturating_sub(limit);
        Ok(guard[skip..].to_vec())
    }

    async fn append_message(
        &self,
        _s: &str,
        _r: Option<&str>,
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
        _error: Option<&str>,
    ) -> Result<(), AgentError> {
        self.statuses
            .lock()
            .unwrap()
            .push((run_id.to_string(), status.to_string()));
        Ok(())
    }

    async fn add_run_usage(&self, _r: &str, _t: i64, _u: i64) -> Result<(), AgentError> {
        Ok(())
    }

    async fn record_tool_call(&self, record: ToolCallRecord) -> Result<(), AgentError> {
        self.tool_calls.lock().unwrap().push(record);
        Ok(())
    }

    async fn take_queued_inputs(
        &self,
        _s: &str,
        _k: &[&str],
    ) -> Result<Vec<QueuedInputRecord>, AgentError> {
        Ok(Vec::new())
    }

    async fn record_usage(&self, entry: UsageEntry) -> Result<(), AgentError> {
        self.usage.lock().unwrap().push(entry);
        Ok(())
    }

    async fn save_plan(&self, plan: SavePlan) -> Result<(), AgentError> {
        self.plans.lock().unwrap().insert(plan.id.clone(), plan);
        Ok(())
    }

    async fn set_plan_status(
        &self,
        plan_id: &str,
        status: &str,
        revision: i64,
    ) -> Result<(), AgentError> {
        self.plan_status
            .lock()
            .unwrap()
            .insert(plan_id.to_string(), (status.to_string(), revision));
        if let Some(plan) = self.plans.lock().unwrap().get_mut(plan_id) {
            plan.status = status.to_string();
            plan.revision = revision;
        }
        Ok(())
    }

    async fn set_plan_goal(
        &self,
        plan_id: &str,
        goal_status: &str,
        loop_count: i64,
    ) -> Result<(), AgentError> {
        if let Some(plan) = self.plans.lock().unwrap().get_mut(plan_id) {
            plan.goal_status = Some(goal_status.to_string());
            plan.loop_count = loop_count;
        }
        Ok(())
    }

    async fn add_plan_revision(&self, revision: SavePlanRevision) -> Result<(), AgentError> {
        self.revisions.lock().unwrap().push(revision);
        Ok(())
    }

    async fn set_node_status(
        &self,
        plan_id: &str,
        node_key: &str,
        status: &str,
        verdict_json: Option<&str>,
        attempts: Option<i64>,
    ) -> Result<(), AgentError> {
        let mut guard = self.node_state.lock().unwrap();
        let entry = guard
            .entry((plan_id.to_string(), node_key.to_string()))
            .or_insert_with(|| (status.to_string(), None, 0));
        entry.0 = status.to_string();
        if let Some(verdict) = verdict_json {
            entry.1 = Some(verdict.to_string());
        }
        if let Some(attempts) = attempts {
            entry.2 = attempts;
        }
        Ok(())
    }

    async fn load_plan(&self, plan_id: &str) -> Result<Option<SavedPlan>, AgentError> {
        let plans = self.plans.lock().unwrap();
        let Some(plan) = plans.get(plan_id) else {
            return Ok(None);
        };
        let node_state = self.node_state.lock().unwrap();
        Ok(Some(SavedPlan {
            id: plan.id.clone(),
            objective: plan.objective.clone(),
            revision: plan.revision,
            status: plan.status.clone(),
            analysis: plan.analysis.clone(),
            scope_snapshot_json: plan.scope_snapshot_json.clone(),
            goal_status: plan.goal_status.clone(),
            loop_count: plan.loop_count,
            goal_criteria_json: plan.goal_criteria_json.clone(),
            nodes: plan
                .nodes
                .iter()
                .map(|node| {
                    let (status, _, attempts) = node_state
                        .get(&(plan.id.clone(), node.node_key.clone()))
                        .cloned()
                        .unwrap_or((node.status.clone(), None, 0));
                    SavedPlanNode {
                        node_key: node.node_key.clone(),
                        title: node.title.clone(),
                        kind: node.kind.clone(),
                        status,
                        depends_on: node.depends_on.clone(),
                        tool_hint: node.tool_hint.clone(),
                        acceptance_json: node.acceptance_json.clone(),
                        intent_json: node.intent_json.clone(),
                        asset_ids: node.asset_ids.clone(),
                        verdict_json: node.verdict_json.clone(),
                        attempts,
                        position: node.position,
                    }
                })
                .collect(),
        }))
    }

    async fn save_evidence(&self, input: SaveEvidence) -> Result<EvidenceRef, AgentError> {
        let mut counter = self.evidence_counter.lock().unwrap();
        *counter += 1;
        let id = format!("ev_{}", *counter);
        let bytes = input.bytes.len() as i64;
        let run_id = input.run_id.clone().unwrap_or_default();
        self.evidence.lock().unwrap().push(input);
        self.evidence_ids.lock().unwrap().push((id.clone(), run_id));
        Ok(EvidenceRef {
            id,
            sha256: "0".repeat(64),
            bytes,
        })
    }

    async fn attach_tool_evidence(&self, _t: &str, _e: &str) -> Result<(), AgentError> {
        Ok(())
    }

    async fn record_evaluation(&self, input: SaveEvaluation) -> Result<(), AgentError> {
        self.evaluations.lock().unwrap().push(input);
        Ok(())
    }

    async fn record_compaction(&self, input: SaveCompaction) -> Result<(), AgentError> {
        self.compactions.lock().unwrap().push(input);
        Ok(())
    }

    async fn save_checkpoint(&self, run_id: &str, checkpoint_json: &str) -> Result<(), AgentError> {
        self.checkpoints
            .lock()
            .unwrap()
            .insert(run_id.to_string(), checkpoint_json.to_string());
        Ok(())
    }

    async fn latest_checkpoint(&self, _session_id: &str) -> Result<Option<String>, AgentError> {
        Ok(self.checkpoints.lock().unwrap().values().next().cloned())
    }

    async fn evidence_for_run(&self, run_id: &str) -> Result<Vec<String>, AgentError> {
        Ok(self
            .evidence_ids
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, run)| run == run_id)
            .map(|(id, _)| id.clone())
            .collect())
    }
}

// ---------------------------------------------------------------- 支架

fn profile(name: &str, model: &str, local: bool) -> ModelProfile {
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
        context_window: Some(32_000),
        model_max_context: Some(32_000),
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
    }
}

fn binding(role: Role, profile: &str) -> RoleBinding {
    RoleBinding {
        role,
        profile: profile.to_string(),
        temperature: None,
        max_output: None,
        thinking: None,
        fallbacks: vec![],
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
    let channel_store = Arc::new(ChannelMemory::default());
    channel_store.seed("s_1");
    let channel = ChannelWriter::spawn(channel_store.clone(), ChannelBus::new(128));
    Rig {
        _dir: dir,
        workdir,
        channel_store,
        agent_store,
        channel,
        deltas: DeltaBus::new(64),
    }
}

fn spec(rig: &Rig, executor: Arc<dyn Provider>, runtime: Arc<ModelRuntime>) -> RunSpec {
    let mut spec = RunSpec::new(
        "s_1",
        "r_1",
        rig.workdir.clone(),
        Arc::new(ToolRegistry::builtin_with_ceiling(RiskLevel::Medium)),
        executor,
        rig.agent_store.clone(),
        rig.channel.clone(),
        rig.deltas.clone(),
        CancellationToken::new(),
    );
    spec.tool_timeout = std::time::Duration::from_secs(20);
    spec.roles = Some(runtime);
    spec.context_window = 32_000;
    spec.enable_planning = true;
    spec
}

/// 构造「executor + planner」的运行时（三管理器压缩事件需要 roles）。
fn runtime_with(
    executor: Arc<dyn Provider>,
    planner: Option<Arc<dyn Provider>>,
    judge: Option<Arc<dyn Provider>>,
) -> Arc<ModelRuntime> {
    let mut handles = vec![ProfileHandle::new(
        profile("exec", "exec-model", false),
        executor,
    )];
    let mut bindings = vec![binding(Role::Executor, "exec")];
    if let Some(planner) = planner {
        handles.push(ProfileHandle::new(
            profile("planner", "planner-model", false),
            planner,
        ));
        bindings.push(binding(Role::Planner, "planner"));
    }
    if let Some(judge) = judge {
        handles.push(ProfileHandle::new(
            profile("judge", "judge-model", false),
            judge,
        ));
        bindings.push(binding(Role::Judge, "judge"));
    }
    Arc::new(ModelRuntime::new(handles, bindings, Some("exec".into())))
}

fn plan_reply(payload: serde_json::Value) -> FakeReply {
    FakeReply::text(&payload.to_string())
}

fn write_tool_reply(path: &str, content: &str) -> FakeReply {
    FakeReply::tool_call(
        "call_w",
        "write",
        &serde_json::json!({ "path": path, "content": content }).to_string(),
    )
}

// ---------------------------------------------------------------- 测试

#[tokio::test]
async fn goal_run_advances_nodes_and_binds_evidence_to_the_verdict() {
    let planner = Arc::new(FakeProvider::new(
        "planner-model",
        vec![plan_reply(serde_json::json!({
            "objective": "写一个产物并验收",
            "nodes": [
                { "id": "T1", "title": "写文件", "kind": "work", "depends_on": [],
                  "acceptance": { "kind": "command", "command": "echo ok", "expect_exit": 0 } },
                { "id": "C1", "title": "验收产物", "kind": "check", "depends_on": ["T1"],
                  "acceptance": { "kind": "artifact", "path": "out.txt", "min_bytes": 5 } }
            ]
        }))],
    ));
    let executor = Arc::new(FakeProvider::new(
        "exec-model",
        vec![
            write_tool_reply("out.txt", "hello world"),
            FakeReply::text("已经写好 out.txt"),
        ],
    ));
    let runtime = runtime_with(executor.clone(), Some(planner.clone()), None);

    let agent_store = AgentMemory::with_user("写 out.txt");
    let rig = rig(agent_store.clone());
    let outcome = execute(spec(&rig, executor.clone(), runtime)).await;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.error);

    // 计划：T1（executor 两轮）、C1（check 直接跑验收，不调 executor）
    assert_eq!(planner.calls().len(), 1);
    assert_eq!(executor.calls().len(), 2, "只有 T1 需要 executor");

    // 节点状态
    let plans = agent_store.plans();
    assert_eq!(plans.len(), 1);
    let plan_id = plans[0].id.clone();
    assert_eq!(plans[0].nodes.len(), 2);
    assert_eq!(agent_store.node(&plan_id, "T1").unwrap().0, "done");
    let (c1_status, c1_verdict, _) = agent_store.node(&plan_id, "C1").unwrap();
    assert_eq!(c1_status, "done");
    assert!(c1_verdict.unwrap().contains("\"passed\":true"));

    // 证据落盘（artifact）并绑定到 verdict（T1 也有命令验收证据，因此按 artifact 筛选）
    let evidence = agent_store.evidence();
    assert_eq!(
        evidence.len(),
        2,
        "T1 命令验收 + C1 artifact 验收各一份证据"
    );
    let artifact_evidence = evidence
        .iter()
        .find(|row| row.kind == "artifact")
        .expect("artifact 证据");
    assert_eq!(artifact_evidence.bytes, b"hello world");
    let artifact_id = "ev_2".to_string();

    let evaluations = agent_store.evaluations();
    let c1_eval = evaluations
        .iter()
        .find(|row| row.task_id.as_deref() == Some("C1"))
        .expect("C1 验收记录");
    assert!(c1_eval.passed);
    assert_eq!(c1_eval.source, "deterministic");
    assert_eq!(
        c1_eval.evidence_refs,
        vec![artifact_id.clone()],
        "verdict 必须引用刚落盘的证据"
    );

    // 通道事件
    assert_eq!(rig.channel_store.count("task.created"), 2);
    assert_eq!(rig.channel_store.count("instruction.issued"), 2);
    assert!(rig.channel_store.count("task.status") >= 4);
    let eval_events = rig.channel_store.with_kind("evaluation.result");
    let c1_event = eval_events
        .iter()
        .find(|msg| msg.payload["task_id"] == "C1")
        .expect("C1 evaluation.result 事件");
    assert_eq!(c1_event.payload["passed"], true);
    assert_eq!(c1_event.payload["evidence_refs"][0], artifact_id);
    let outcome_event = rig.channel_store.with_kind("goal.outcome");
    assert_eq!(outcome_event.len(), 1);
    assert_eq!(outcome_event[0].payload["outcome"], "met");

    // 检查点写入
    let checkpoints = agent_store.checkpoints();
    assert!(
        checkpoints
            .values()
            .any(|text| text.contains("\"completed\"") && text.contains("C1")),
        "{checkpoints:?}"
    );
    // 三个管理器都做了压缩判定（阈值同源）
    let compactions = agent_store.compactions();
    let managers: Vec<&str> = compactions.iter().map(|row| row.manager.as_str()).collect();
    assert!(managers.contains(&"execution"), "{managers:?}");
    assert!(managers.contains(&"plan"), "{managers:?}");
    assert!(managers.contains(&"eval"), "{managers:?}");
    let thresholds: std::collections::BTreeSet<i64> =
        compactions.iter().map(|row| row.threshold).collect();
    assert_eq!(
        thresholds.len(),
        1,
        "三个管理器的阈值必须一致: {thresholds:?}"
    );
    assert_eq!(*thresholds.iter().next().unwrap(), 25_600);
}

#[tokio::test]
async fn failing_check_retries_once_then_marks_node_failed_and_run_failed() {
    let planner = Arc::new(FakeProvider::new(
        "planner-model",
        vec![plan_reply(serde_json::json!({
            "objective": "验收不存在的产物",
            "nodes": [
                { "id": "C1", "title": "验收 missing.txt", "kind": "check", "depends_on": [],
                  "acceptance": { "kind": "artifact", "path": "missing.txt" } }
            ]
        }))],
    ));
    let executor = Arc::new(FakeProvider::new("exec-model", vec![]));
    let runtime = runtime_with(executor.clone(), Some(planner), None);

    let agent_store = AgentMemory::with_user("做点什么");
    let rig = rig(agent_store.clone());
    let mut run_spec = spec(&rig, executor.clone(), runtime);
    // 旧单次计划行为（0.3.2 起默认 max_loops=3 会在未达成时触发 goal 评估/重规划）
    run_spec.max_plan_loops = 0;
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "failed");
    assert!(outcome.error.unwrap().contains("C1"), "错误应指出失败节点");
    assert_eq!(executor.calls().len(), 0, "check 节点不需要 executor");

    // 两次尝试（首次 + 一次重试），都失败
    let evaluations = agent_store.evaluations();
    assert_eq!(evaluations.len(), 2);
    assert!(evaluations.iter().all(|row| !row.passed));
    let plans = agent_store.plans();
    let plan_id = plans[0].id.clone();
    let (status, _, attempts) = agent_store.node(&plan_id, "C1").unwrap();
    assert_eq!(status, "failed");
    assert_eq!(attempts, 2);

    // 重试反馈 + 最终失败反馈（已终止）+ goal.outcome unmet
    assert_eq!(rig.channel_store.count("feedback"), 2);
    let feedbacks = rig.channel_store.with_kind("feedback");
    assert!(
        feedbacks.iter().any(|message| message.payload["text"]
            .as_str()
            .unwrap_or("")
            .contains("已终止")),
        "最终失败也要有明确反馈：{feedbacks:?}"
    );
    let outcome_event = rig.channel_store.with_kind("goal.outcome");
    assert_eq!(outcome_event[0].payload["outcome"], "unmet");
    assert_eq!(agent_store.status().as_deref(), Some("failed"));
}

#[tokio::test]
async fn resume_skips_completed_nodes_and_runs_only_the_remaining_one() {
    let agent_store = AgentMemory::with_user("继续上次的任务");
    // 预置计划：T1 已完成，T2 仍 pending
    agent_store
        .save_plan(SavePlan {
            id: "p_resume".into(),
            session_id: "s_1".into(),
            run_id: "r_old".into(),
            objective: "两段任务".into(),
            revision: 0,
            status: "active".into(),
            analysis: None,
            scope_snapshot_json: None,
            goal_status: Some("pending".into()),
            loop_count: 0,
            goal_criteria_json: None,
            nodes: vec![
                SavePlanNode {
                    node_key: "T1".into(),
                    title: "第一段".into(),
                    kind: "work".into(),
                    status: "done".into(),
                    depends_on: vec![],
                    tool_hint: None,
                    acceptance_json: Some(
                        r#"{"kind":"command","command":"echo ok","expect_exit":0}"#.into(),
                    ),
                    intent_json: None,
                    asset_ids: vec![],
                    verdict_json: None,
                    attempts: 0,
                    position: 0,
                },
                SavePlanNode {
                    node_key: "T2".into(),
                    title: "第二段".into(),
                    kind: "work".into(),
                    status: "pending".into(),
                    depends_on: vec!["T1".into()],
                    tool_hint: None,
                    acceptance_json: Some(
                        r#"{"kind":"command","command":"echo ok","expect_exit":0}"#.into(),
                    ),
                    intent_json: Some(
                        r#"{"hypothesis":"续跑节点假设","vuln_class":"exposure","verify_method":"检查备份文件可下载","evidence_required":"下载响应原文"}"#.into(),
                    ),
                    asset_ids: vec!["asset_resume".into()],
                    verdict_json: None,
                    attempts: 0,
                    position: 1,
                },
            ],
        })
        .await
        .unwrap();
    agent_store
        .set_node_status("p_resume", "T1", "done", None, Some(1))
        .await
        .unwrap();

    let executor = Arc::new(FakeProvider::new(
        "exec-model",
        vec![FakeReply::text("完成第二段")],
    ));
    let runtime = runtime_with(executor.clone(), None, None);
    let rig = rig(agent_store.clone());
    let mut run_spec = spec(&rig, executor.clone(), runtime);
    run_spec.enable_planning = false;
    run_spec.resume_plan_id = Some("p_resume".into());

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.error);

    // 只跑了 T2：executor 调用 1 次，instruction 只发 1 条且是 T2
    assert_eq!(executor.calls().len(), 1);
    let instructions = rig.channel_store.with_kind("instruction.issued");
    assert_eq!(instructions.len(), 1);
    assert_eq!(instructions[0].payload["task_id"], "T2");
    let instruction_text = instructions[0].payload["instruction"]
        .as_str()
        .unwrap_or("");
    assert!(
        instruction_text.contains("攻击意图：假设：续跑节点假设"),
        "恢复后仍渲染攻击意图: {instruction_text}"
    );
    assert!(
        instruction_text.contains("锚定资产：asset_resume"),
        "恢复后仍渲染锚定资产: {instruction_text}"
    );
    // 恢复提示
    let notices = rig.channel_store.with_kind("notice");
    assert!(
        notices
            .iter()
            .any(|msg| msg.payload["code"] == "resume_from_checkpoint"),
        "{notices:?}"
    );
    // T1 仍是 done，T2 变 done
    assert_eq!(agent_store.node("p_resume", "T1").unwrap().0, "done");
    assert_eq!(agent_store.node("p_resume", "T2").unwrap().0, "done");
}

#[tokio::test]
async fn manual_acceptance_judged_by_cloud_needs_real_evidence_refs() {
    let planner = Arc::new(FakeProvider::new(
        "planner-model",
        vec![plan_reply(serde_json::json!({
            "objective": "写文档并语义验收",
            "nodes": [
                { "id": "T1", "title": "写文档", "kind": "work", "depends_on": [],
                  "acceptance": { "kind": "manual", "criteria": "报告包含明确结论且字节数不少于200" } }
            ]
        }))],
    ));
    let executor = Arc::new(FakeProvider::new(
        "exec-model",
        vec![
            FakeReply::text("文档写好了"),
            FakeReply::text("文档又改了一遍"),
        ],
    ));
    // judge 两次都编造证据引用
    let judge = Arc::new(FakeProvider::repeating(
        "judge-model",
        FakeReply::text(r#"{"passed":true,"evidence_refs":["ev_fake"],"reason":"看起来不错"}"#),
    ));
    let runtime = runtime_with(executor.clone(), Some(planner), Some(judge.clone()));

    let agent_store = AgentMemory::with_user("写文档");
    agent_store.seed_evidence("r_1", "ev_real");
    let rig = rig(agent_store.clone());
    let mut run_spec = spec(&rig, executor.clone(), runtime);
    // 旧单次计划行为：不触发 goal 级 judge / 重规划
    run_spec.max_plan_loops = 0;
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "failed", "无有效证据引用的 judge 不得通过");

    assert_eq!(judge.calls().len(), 2, "judge 被调用了两次（两次尝试）");
    let evaluations = agent_store.evaluations();
    assert_eq!(evaluations.len(), 2);
    assert!(evaluations.iter().all(|row| !row.passed));
    assert!(
        evaluations
            .iter()
            .all(|row| row.reason.contains("不存在的证据")),
        "{:?}",
        evaluations
            .iter()
            .map(|row| &row.reason)
            .collect::<Vec<_>>()
    );
    assert_eq!(evaluations[0].source, "judge");
}

#[tokio::test]
async fn node_acceptance_command_passes_through_the_risk_gate() {
    // 风险上限 low：验收命令（bash/powershell = medium）会被风险门拒绝 → 不算已判定
    let planner = Arc::new(FakeProvider::new(
        "planner-model",
        vec![plan_reply(serde_json::json!({
            "objective": "跑命令验收",
            "nodes": [
                { "id": "C1", "title": "验收", "kind": "check", "depends_on": [],
                  "acceptance": { "kind": "command", "command": "echo ok", "expect_exit": 0 } }
            ]
        }))],
    ));
    let executor = Arc::new(FakeProvider::new("exec-model", vec![]));
    let runtime = runtime_with(executor.clone(), Some(planner), None);
    let agent_store = AgentMemory::with_user("验收一下");
    let rig = rig(agent_store.clone());
    let mut run_spec = spec(&rig, executor.clone(), runtime);
    run_spec.tools = Arc::new(ToolRegistry::builtin_with_ceiling(RiskLevel::Low));

    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "failed");
    let evaluations = agent_store.evaluations();
    assert!(!evaluations.is_empty());
    assert!(
        evaluations.iter().all(|row| row.reason.contains("风险门")),
        "{:?}",
        evaluations
            .iter()
            .map(|row| &row.reason)
            .collect::<Vec<_>>()
    );
    assert!(agent_store.evidence().is_empty(), "被拒的验收不产生证据");
}

#[test]
fn acceptance_kinds_round_trip_through_json() {
    // 计划落库时 acceptance 以 JSON 保存，恢复时能读回
    for acceptance in [
        Acceptance::Command {
            command: "cargo test".into(),
            expect_exit: 0,
            stdout_contains: Some("test result: ok".into()),
        },
        Acceptance::Artifact {
            path: "dist/app".into(),
            min_bytes: Some(1024),
        },
        Acceptance::Manual {
            criteria: "报告包含端口清单且不少于200字节".into(),
        },
        Acceptance::Deferred,
    ] {
        let text = serde_json::to_string(&acceptance).unwrap();
        let back: Acceptance = serde_json::from_str(&text).unwrap();
        assert_eq!(back, acceptance);
    }
    // check 节点只能带确定性验收
    assert_eq!(NodeKind::parse("check"), Some(NodeKind::Check));
    assert!(
        Acceptance::Command {
            command: "x".into(),
            expect_exit: 0,
            stdout_contains: None
        }
        .is_deterministic()
    );
    assert!(
        !Acceptance::Manual {
            criteria: "报告包含端口清单且不少于200字节".into()
        }
        .is_deterministic()
    );
}

#[tokio::test]
async fn manual_acceptance_must_carry_judgeable_criteria() {
    // 0.1.1：无判据的 manual 计划必须被 parse_plan 拒绝（planner 会修复重试），
    // 不允许生成"无法判定"的节点再让 judge 失败。
    let bare = serde_json::json!({
        "objective": "语义验收判据校验",
        "nodes": [
            { "id": "T1", "title": "对服务做版本识别", "kind": "work", "depends_on": [],
              "acceptance": { "kind": "manual" } }
        ]
    });
    let plan: wc_agent::plan::Plan = serde_json::from_value(bare).unwrap();
    let err = wc_agent::plan::parse_plan(plan, wc_agent::plan::MAX_PLAN_NODES).unwrap_err();
    assert!(
        err.to_string().contains("manual 验收缺少可判定判据"),
        "无判据的 manual 应被拒: {err}"
    );

    // 带判据的计划应通过校验，并把判据写进 acceptance.summary()。
    let with_criteria = serde_json::json!({
        "objective": "语义验收判据校验",
        "nodes": [
            { "id": "T1", "title": "对服务做版本识别", "kind": "work", "depends_on": [],
              "acceptance": { "kind": "manual", "criteria": "报告含所有开放端口清单且字节数不少于200" } }
        ]
    });
    let plan: wc_agent::plan::Plan = serde_json::from_value(with_criteria).unwrap();
    let plan = wc_agent::plan::parse_plan(plan, wc_agent::plan::MAX_PLAN_NODES).unwrap();
    let summary = plan.nodes[0].acceptance.as_ref().unwrap().summary();
    assert!(
        summary.contains("报告含所有开放端口清单且字节数不少于200"),
        "判据应进入验收摘要供 judge 使用: {summary}"
    );
}

#[tokio::test]
async fn planner_anchors_intent_and_assets_from_session_context() {
    let plan_context = serde_json::json!({
        "scope_entries": ["example.com"],
        "scope_mode": "approval",
        "assets": [
            {"id": "asset_order", "kind": "endpoint", "value": "https://example.com/api/order", "label": "订单接口",
             "facts": [{"fact_type": "fingerprint", "value": "nginx/1.24"}]}
        ],
        "uncovered_assets": [
            {"id": "asset_order", "kind": "endpoint", "value": "https://example.com/api/order"}
        ],
        "findings": [
            {"id": "f_1", "kind": "insight", "content": "登录态可复用"}
        ],
        "coverage": {"assets_total": 1, "covered": 0, "uncovered": 1}
    });
    let env: Arc<dyn wc_tools::ToolEnv> = Arc::new(
        wc_tools::FakeToolEnv::default().with_response("plan_context", plan_context),
    );

    let planner = Arc::new(FakeProvider::new(
        "planner-model",
        vec![plan_reply(serde_json::json!({
            "objective": "验证订单接口越权",
            "analysis": "已有订单端点与低权会话",
            "nodes": [
                { "id": "T1", "title": "三视角对比订单详情", "kind": "work", "depends_on": [],
                  "intent": {
                    "hypothesis": "低权用户可读取他人订单",
                    "vuln_class": "idor",
                    "verify_method": "用低权 token 重放 /api/order/1001 对比响应",
                    "evidence_required": "三视角请求与响应原文",
                    "severity": "high"
                  },
                  "asset_ids": ["asset_order"],
                  "acceptance": { "kind": "command", "command": "echo ok", "expect_exit": 0 } }
            ]
        }))],
    ));
    let executor = Arc::new(FakeProvider::new(
        "exec-model",
        vec![FakeReply::text("已完成三视角对比，存在越权")],
    ));
    let runtime = runtime_with(executor.clone(), Some(planner.clone()), None);
    let agent_store = AgentMemory::with_user("验证 example.com 订单接口越权");
    let rig = rig(agent_store.clone());
    let mut run_spec = spec(&rig, executor.clone(), runtime);
    run_spec.env = Some(env);
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.error);

    // planner 看到授权范围 / 资产 / 未覆盖资产 / 既有发现
    let planner_calls = planner.calls();
    let planner_prompt = planner_calls[0].messages.last().unwrap().content.clone();
    assert!(
        planner_prompt.contains("asset_order | endpoint | https://example.com/api/order"),
        "{planner_prompt}"
    );
    assert!(planner_prompt.contains("未覆盖资产"), "{planner_prompt}");
    assert!(planner_prompt.contains("登录态可复用"), "{planner_prompt}");
    assert!(
        planner_prompt.contains("授权范围（target_scope）：example.com"),
        "{planner_prompt}"
    );

    // 落库：意图、锚定资产、范围快照
    let plans = agent_store.plans();
    assert_eq!(plans.len(), 1);
    assert!(
        plans[0]
            .scope_snapshot_json
            .as_deref()
            .unwrap()
            .contains("example.com")
    );
    let node = &plans[0].nodes[0];
    assert!(
        node.intent_json
            .as_deref()
            .unwrap()
            .contains("低权用户可读取他人订单")
    );
    assert_eq!(node.asset_ids, vec!["asset_order".to_string()]);

    // 通道：task.created 带 intent/asset_ids，instruction 带攻击意图与资产值
    let created = rig.channel_store.with_kind("task.created");
    assert_eq!(created[0].payload["asset_ids"][0], "asset_order");
    assert_eq!(created[0].payload["intent"]["vuln_class"], "idor");
    let instructions = rig.channel_store.with_kind("instruction.issued");
    let text = instructions[0].payload["instruction"]
        .as_str()
        .unwrap_or("");
    assert!(
        text.contains("攻击意图：假设：低权用户可读取他人订单"),
        "{text}"
    );
    assert!(
        text.contains("锚定资产：asset_order（endpoint https://example.com/api/order）"),
        "{text}"
    );

    // 执行器 system prompt 带资产图例
    let exec_calls = executor.calls();
    let system = exec_calls[0].messages[0].content.clone();
    assert!(
        system.contains("[资产清单]")
            && system.contains("asset_order | endpoint | https://example.com/api/order"),
        "{system}"
    );
}

#[tokio::test]
async fn goal_unmet_triggers_revision_and_second_round_meets_goal() {
    let planner = Arc::new(FakeProvider::new(
        "planner-model",
        vec![
            plan_reply(serde_json::json!({
                "objective": "完成验证",
                "nodes": [
                    { "id": "C1", "title": "旧验收", "kind": "check", "depends_on": [],
                      "acceptance": { "kind": "command", "command": "exit 1", "expect_exit": 0 } }
                ]
            })),
            plan_reply(serde_json::json!({
                "reason": "旧验收命令必然失败，改为正确验收",
                "gaps": ["节点 C1 失败"],
                "drop": ["C1"],
                "modify": [],
                "add": [
                    { "id": "C2", "title": "正确验收", "kind": "check", "depends_on": [],
                      "acceptance": { "kind": "command", "command": "echo ok", "expect_exit": 0 } }
                ]
            })),
        ],
    ));
    let executor = Arc::new(FakeProvider::new("exec-model", vec![]));
    let runtime = runtime_with(executor.clone(), Some(planner.clone()), None);
    let agent_store = AgentMemory::with_user("完成验证");
    let rig = rig(agent_store.clone());
    let mut run_spec = spec(&rig, executor.clone(), runtime);
    // 确定性 goal 评估驱动重规划（judge 由单测覆盖）
    run_spec.goal_eval_enabled = false;
    run_spec.max_plan_loops = 3;
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.error);

    // planner 被调用两次：初始规划 + 增量修订；修订 prompt 带 gaps 与节点结果
    let planner_calls = planner.calls();
    assert_eq!(planner_calls.len(), 2, "应有初始规划与一次增量重规划");
    let revise_prompt = planner_calls[1].messages.last().unwrap().content.clone();
    assert!(revise_prompt.contains("目标评估未达成"), "{revise_prompt}");
    assert!(revise_prompt.contains("节点 C1"), "{revise_prompt}");
    assert!(revise_prompt.contains("当前计划节点状态与结果"), "{revise_prompt}");

    // 修订记录落库
    let revisions = agent_store.revisions();
    assert_eq!(revisions.len(), 1);
    assert_eq!(revisions[0].revision, 1);
    assert_eq!(revisions[0].loop_count, 1);
    assert!(revisions[0].reason.contains("旧验收命令必然失败"));
    assert!(revisions[0].gaps.iter().any(|gap| gap.contains("C1")));
    let changes = revisions[0].changes_json.as_deref().unwrap();
    assert!(changes.contains("C2") && changes.contains("C1"), "{changes}");

    // 计划状态：revision=1、loop_count=1；C1 废弃、C2 完成
    let plans = agent_store.plans();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].revision, 1);
    assert_eq!(plans[0].loop_count, 1);
    let c1 = plans[0].nodes.iter().find(|node| node.node_key == "C1").unwrap();
    let c2 = plans[0].nodes.iter().find(|node| node.node_key == "C2").unwrap();
    assert_eq!(c1.status, "superseded");
    assert!(c1.verdict_json.is_some(), "废弃节点保留原验收判定");
    assert_eq!(c2.status, "pending", "重规划保存时新增节点为 pending");
    let plan_id = plans[0].id.clone();
    assert_eq!(agent_store.node(&plan_id, "C1").unwrap().0, "superseded");
    assert_eq!(agent_store.node(&plan_id, "C2").unwrap().0, "done");

    // 通道事件：plan.revised(revision=1) / task.created(C2) / task.status(superseded) / goal.outcome(met, loops=1)
    let revised_events = rig.channel_store.with_kind("revised");
    assert!(revised_events.len() >= 2, "{revised_events:?}");
    let last_revised = revised_events.last().unwrap();
    assert_eq!(last_revised.payload["revision"], 1);
    assert!(last_revised.payload["reason"].as_str().unwrap().contains("旧验收"));
    assert!(!last_revised.payload["gaps"].as_array().unwrap().is_empty());
    let created = rig.channel_store.with_kind("task.created");
    assert!(created.iter().any(|msg| msg.payload["task_id"] == "C2"));
    let statuses = rig.channel_store.with_kind("task.status");
    assert!(
        statuses
            .iter()
            .any(|msg| msg.payload["task_id"] == "C1" && msg.payload["status"] == "superseded"),
        "{statuses:?}"
    );
    let outcome_events = rig.channel_store.with_kind("goal.outcome");
    assert_eq!(outcome_events.len(), 1);
    assert_eq!(outcome_events[0].payload["outcome"], "met");
    assert_eq!(outcome_events[0].payload["loops"], 1);
}

#[tokio::test]
async fn max_plan_loops_zero_keeps_single_pass_behavior() {
    let planner = Arc::new(FakeProvider::new(
        "planner-model",
        vec![plan_reply(serde_json::json!({
            "objective": "完成验证",
            "nodes": [
                { "id": "C1", "title": "旧验收", "kind": "check", "depends_on": [],
                  "acceptance": { "kind": "command", "command": "exit 1", "expect_exit": 0 } }
            ]
        }))],
    ));
    let executor = Arc::new(FakeProvider::new("exec-model", vec![]));
    let runtime = runtime_with(executor.clone(), Some(planner.clone()), None);
    let agent_store = AgentMemory::with_user("完成验证");
    let rig = rig(agent_store.clone());
    let mut run_spec = spec(&rig, executor.clone(), runtime);
    run_spec.max_plan_loops = 0;
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "failed");
    assert_eq!(planner.calls().len(), 1, "max_loops=0 不应重规划");
    assert!(agent_store.revisions().is_empty());
    let plans = agent_store.plans();
    assert_eq!(plans[0].revision, 0);
    assert_eq!(plans[0].loop_count, 0);
    let outcome_events = rig.channel_store.with_kind("goal.outcome");
    assert_eq!(outcome_events[0].payload["outcome"], "unmet");
    assert_eq!(outcome_events[0].payload["loops"], 0);
    assert!(
        outcome_events[0].payload["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap.as_str().unwrap().contains("C1"))
    );
}

#[tokio::test]
async fn goal_judge_can_mark_goal_met_without_replanning() {
    let planner = Arc::new(FakeProvider::new(
        "planner-model",
        vec![plan_reply(serde_json::json!({
            "objective": "完成验证",
            "nodes": [
                { "id": "C1", "title": "旧验收", "kind": "check", "depends_on": [],
                  "acceptance": { "kind": "command", "command": "exit 1", "expect_exit": 0 } }
            ]
        }))],
    ));
    let executor = Arc::new(FakeProvider::new("exec-model", vec![]));
    let judge = Arc::new(FakeProvider::new(
        "judge-model",
        vec![FakeReply::text(
            r#"{"met":true,"gaps":[],"evidence_refs":["ev_1"],"reason":"目标已由证据证明"}"#,
        )],
    ));
    let runtime = runtime_with(executor.clone(), Some(planner.clone()), Some(judge));
    let agent_store = AgentMemory::with_user("完成验证");
    let rig = rig(agent_store.clone());
    let run_spec = spec(&rig, executor.clone(), runtime);
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.error);
    assert_eq!(planner.calls().len(), 1, "goal judge 判定达成后不应重规划");
    assert!(agent_store.revisions().is_empty());
    let outcome_events = rig.channel_store.with_kind("goal.outcome");
    assert_eq!(outcome_events[0].payload["outcome"], "met");
    assert_eq!(outcome_events[0].payload["source"], "judge");
    assert_eq!(outcome_events[0].payload["loops"], 0);
}
