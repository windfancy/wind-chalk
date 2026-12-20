//! M3 验收测试：计划-执行-验收-证据闭环、检查点恢复、三管理器压缩事件、judge 证据约束。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use wc_agent::plan::{Acceptance, NodeKind};
use wc_agent::{
    AgentError, AgentStore, DeltaBus, EvidenceRef, MessageRecord, QueuedInputRecord, RunSpec,
    SaveCompaction, SaveEvaluation, SaveEvidence, SavePlan, SavePlanNode, SavedPlan, SavedPlanNode,
    ToolCallRecord, UsageEntry, execute,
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
}

impl AgentMemory {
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
    let outcome = execute(spec(&rig, executor.clone(), runtime)).await;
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
                  "acceptance": { "kind": "manual" } }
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
    let rig = rig(agent_store.clone());
    let outcome = execute(spec(&rig, executor.clone(), runtime)).await;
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
        Acceptance::Manual,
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
    assert!(!Acceptance::Manual.is_deterministic());
}
