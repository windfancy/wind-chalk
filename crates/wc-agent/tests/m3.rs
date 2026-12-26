//! M3 集成测试：纯 work 计划执行、节点失败/跳过传播、检查点恢复、规划失败与审批回归。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use wc_agent::plan::{Plan, parse_plan, MAX_PLAN_NODES};
use wc_agent::{
    AgentError, AgentStore, DeltaBus, EvidenceRef, MessageRecord, QueuedInputRecord, RunSpec,
    SaveCompaction, SaveEvidence, SavePlan, SavePlanNode, SavedPlan, SavedPlanNode, ToolCallStart,
    UsageEntry, execute,
};
use wc_channel::{ChannelBus, ChannelError, ChannelStore, ChannelWriter};
use wc_core::profile::{CacheMode, Caps, ModelProfile, Protocol};
use wc_core::roles::{Role, RoleBinding};
use wc_core::{ChannelFilter, ChannelMessage, NewChannelMessage};
use wc_llm::{FakeProvider, FakeReply, ModelRuntime, ProfileHandle, Provider};
use wc_tools::{RiskLevel, ToolRegistry};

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
        self.messages().into_iter().filter(|msg| msg.kind == kind).collect()
    }
}

#[async_trait]
impl ChannelStore for ChannelMemory {
    async fn append_batch(&self, items: Vec<NewChannelMessage>) -> Result<Vec<ChannelMessage>, ChannelError> {
        let mut guard = self.inner.lock().unwrap();
        let mut saved = Vec::new();
        for item in items {
            let counter = guard.0.get_mut(&item.session_id)
                .ok_or_else(|| ChannelError::SessionNotFound(item.session_id.clone()))?;
            *counter += 1;
            let message = ChannelMessage {
                seq: *counter, session_id: item.session_id, run_id: item.run_id,
                channel: item.channel, kind: item.kind, actor: item.actor,
                task_id: item.task_id, corr_id: item.corr_id, ts: 0, payload: item.payload,
            };
            guard.1.push(message.clone());
            saved.push(message);
        }
        Ok(saved)
    }
    async fn read_after(&self, session_id: &str, after_seq: i64, filter: &ChannelFilter, limit: usize)
        -> Result<Vec<ChannelMessage>, ChannelError> {
        let guard = self.inner.lock().unwrap();
        Ok(guard.1.iter()
            .filter(|msg| msg.session_id == session_id && msg.seq > after_seq)
            .filter(|msg| filter.channel.is_none_or(|ch| msg.channel == ch))
            .take(limit).cloned().collect())
    }
    async fn read_and_advance(&self, _s: &str, _c: &str, _f: &ChannelFilter, _l: usize)
        -> Result<Vec<ChannelMessage>, ChannelError> { Ok(Vec::new()) }
    async fn cursor(&self, _s: &str, _c: &str) -> Result<i64, ChannelError> { Ok(0) }
}

#[derive(Debug, Clone)]
struct RecordedToolCall { id: String, tool_name: String, status: String }

#[derive(Default)]
struct AgentMemory {
    messages: Mutex<Vec<MessageRecord>>,
    tool_calls: Mutex<Vec<RecordedToolCall>>,
    usage: Mutex<Vec<UsageEntry>>,
    statuses: Mutex<Vec<(String, String)>>,
    plans: Mutex<HashMap<String, SavePlan>>,
    node_state: Mutex<HashMap<(String, String), (String, i64)>>,
    plan_status: Mutex<HashMap<String, (String, i64)>>,
    evidence: Mutex<Vec<SaveEvidence>>,
    evidence_ids: Mutex<Vec<(String, String)>>,
    evidence_counter: Mutex<u32>,
    compactions: Mutex<Vec<SaveCompaction>>,
    checkpoints: Mutex<HashMap<String, String>>,
    findings: Mutex<Vec<wc_agent::board::BoardFinding>>,
    approval_decisions: Mutex<Vec<wc_agent::ApprovalDecisionRecord>>,
}

impl AgentMemory {
    fn with_user(text: &str) -> Arc<Self> {
        let store = Arc::new(Self::default());
        store.messages.lock().unwrap().push(MessageRecord {
            id: 1, channel_seq: 1, role: "user".into(),
            content_json: serde_json::json!({ "text": text }).to_string(),
            provider: None, model: None, agent_role: None,
        });
        store
    }
    fn status(&self) -> Option<String> {
        self.statuses.lock().unwrap().last().map(|(_, s)| s.clone())
    }
    fn plans(&self) -> Vec<SavePlan> { self.plans.lock().unwrap().values().cloned().collect() }
    fn node(&self, plan_id: &str, key: &str) -> Option<(String, i64)> {
        self.node_state.lock().unwrap().get(&(plan_id.to_string(), key.to_string())).cloned()
    }
    fn compactions(&self) -> Vec<SaveCompaction> { self.compactions.lock().unwrap().clone() }
    fn checkpoints(&self) -> HashMap<String, String> { self.checkpoints.lock().unwrap().clone() }
}

#[async_trait]
impl AgentStore for AgentMemory {
    async fn record_approval_decision(&self, record: wc_agent::ApprovalDecisionRecord) -> Result<(), AgentError> {
        self.approval_decisions.lock().unwrap().push(record);
        Ok(())
    }
    async fn history(&self, _s: &str, limit: usize) -> Result<Vec<MessageRecord>, AgentError> {
        let guard = self.messages.lock().unwrap();
        let skip = guard.len().saturating_sub(limit);
        Ok(guard[skip..].to_vec())
    }
    async fn append_message(&self, _s: &str, _r: Option<&str>, role: &str, content_json: &str,
        provider: Option<&str>, model: Option<&str>, agent_role: Option<&str>) -> Result<MessageRecord, AgentError> {
        let mut guard = self.messages.lock().unwrap();
        let id = guard.len() as i64 + 1;
        let record = MessageRecord {
            id, channel_seq: id, role: role.to_string(), content_json: content_json.to_string(),
            provider: provider.map(str::to_string), model: model.map(str::to_string),
            agent_role: agent_role.map(str::to_string),
        };
        guard.push(record.clone());
        Ok(record)
    }
    async fn append_queued_message(&self, session_id: &str, run_id: Option<&str>, role: &str,
        content_json: &str, _queued_ids: &[i64]) -> Result<MessageRecord, AgentError> {
        self.append_message(session_id, run_id, role, content_json, None, None, None).await
    }
    async fn set_run_status(&self, run_id: &str, status: &str, _error: Option<&str>) -> Result<(), AgentError> {
        self.statuses.lock().unwrap().push((run_id.to_string(), status.to_string()));
        Ok(())
    }
    async fn add_run_usage(&self, _r: &str, _t: i64, _u: i64) -> Result<(), AgentError> { Ok(()) }
    async fn begin_tool_call(&self, start: ToolCallStart) -> Result<String, AgentError> {
        let mut guard = self.tool_calls.lock().unwrap();
        let id = format!("tc_{}", guard.len() + 1);
        guard.push(RecordedToolCall { id: id.clone(), tool_name: start.tool_name, status: "running".into() });
        Ok(id)
    }
    async fn finish_tool_call(&self, record_id: &str, status: &str, _duration_ms: Option<i64>,
        _approval_id: Option<&str>, _evidence_id: Option<&str>) -> Result<(), AgentError> {
        if let Some(record) = self.tool_calls.lock().unwrap().iter_mut().find(|r| r.id == record_id) {
            record.status = status.to_string();
        }
        Ok(())
    }
    async fn take_queued_inputs(&self, _s: &str, _k: &[&str]) -> Result<Vec<QueuedInputRecord>, AgentError> {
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
    async fn set_plan_status(&self, plan_id: &str, status: &str, revision: i64) -> Result<(), AgentError> {
        self.plan_status.lock().unwrap().insert(plan_id.to_string(), (status.to_string(), revision));
        if let Some(plan) = self.plans.lock().unwrap().get_mut(plan_id) {
            plan.status = status.to_string();
            plan.revision = revision;
        }
        Ok(())
    }
    async fn set_node_status(&self, plan_id: &str, node_key: &str, status: &str, attempts: Option<i64>) -> Result<(), AgentError> {
        let mut guard = self.node_state.lock().unwrap();
        let entry = guard.entry((plan_id.to_string(), node_key.to_string())).or_insert_with(|| (status.to_string(), 0));
        entry.0 = status.to_string();
        if let Some(attempts) = attempts { entry.1 = attempts; }
        Ok(())
    }
    async fn load_plan(&self, plan_id: &str) -> Result<Option<SavedPlan>, AgentError> {
        let plans = self.plans.lock().unwrap();
        let Some(plan) = plans.get(plan_id) else { return Ok(None); };
        let node_state = self.node_state.lock().unwrap();
        Ok(Some(SavedPlan {
            id: plan.id.clone(), session_id: plan.session_id.clone(),
            objective: plan.objective.clone(), revision: plan.revision,
            status: plan.status.clone(), analysis: plan.analysis.clone(),
            nodes: plan.nodes.iter().map(|node| {
                let (status, attempts) = node_state
                    .get(&(plan.id.clone(), node.node_key.clone())).cloned()
                    .unwrap_or((node.status.clone(), node.attempts));
                SavedPlanNode {
                    node_key: node.node_key.clone(), title: node.title.clone(), status,
                    depends_on: node.depends_on.clone(), tool_hint: node.tool_hint.clone(),
                    intent_json: node.intent_json.clone(), asset_ids: node.asset_ids.clone(),
                    attempts, position: node.position,
                }
            }).collect(),
        }))
    }
    async fn session_in_tree(&self, root: &str, candidate: &str) -> Result<bool, AgentError> {
        Ok(root == candidate)
    }
    async fn save_evidence(&self, input: SaveEvidence) -> Result<EvidenceRef, AgentError> {
        let mut counter = self.evidence_counter.lock().unwrap();
        *counter += 1;
        let id = format!("ev_{}", *counter);
        let bytes = input.bytes.len() as i64;
        let run_id = input.run_id.clone().unwrap_or_default();
        self.evidence.lock().unwrap().push(input);
        self.evidence_ids.lock().unwrap().push((id.clone(), run_id));
        Ok(EvidenceRef { id, sha256: "0".repeat(64), bytes })
    }
    async fn attach_tool_evidence(&self, _t: &str, _e: &str) -> Result<(), AgentError> { Ok(()) }
    async fn board_add_finding(&self, finding: wc_agent::board::NewBoardFinding) -> Result<Option<wc_agent::board::BoardFinding>, AgentError> {
        let mut rows = self.findings.lock().unwrap();
        let row = wc_agent::board::BoardFinding {
            id: format!("f_{}", rows.len() + 1), session_id: finding.session_id,
            run_id: finding.run_id, task_id: finding.task_id,
            kind: finding.kind.unwrap_or_else(|| "finding".into()),
            content: finding.content, source: finding.source,
            created_at: "2026-01-01T00:00:00Z".into(),
        };
        rows.push(row.clone());
        Ok(Some(row))
    }
    async fn board_list_tasks(&self, _s: &str) -> Result<Vec<wc_agent::board::BoardTask>, AgentError> { Ok(Vec::new()) }
    async fn board_create_task(&self, _t: wc_agent::board::NewBoardTask) -> Result<Option<wc_agent::board::BoardTask>, AgentError> { Ok(None) }
    async fn board_update_task(&self, _id: &str, _p: wc_agent::board::BoardTaskPatch) -> Result<Option<wc_agent::board::BoardTask>, AgentError> { Ok(None) }
    async fn board_list_findings(&self, _s: &str) -> Result<Vec<wc_agent::board::BoardFinding>, AgentError> { Ok(self.findings.lock().unwrap().clone()) }
    async fn board_list_facts(&self, _s: &str) -> Result<Vec<wc_agent::board::ExplorationFact>, AgentError> { Ok(Vec::new()) }
    async fn board_sync_plan_task(&self, _s: &str, _r: Option<&str>, _n: &str, _t: &str, _d: Option<&str>, _st: &str, _o: Option<&str>, _p: i64) -> Result<Option<wc_agent::board::BoardTask>, AgentError> { Ok(None) }
    async fn board_set_task_status_by_node(&self, _s: &str, _n: &str, _st: &str, _r: Option<&str>, _v: Option<&str>) -> Result<(), AgentError> { Ok(()) }
    async fn record_compaction(&self, input: SaveCompaction) -> Result<(), AgentError> {
        self.compactions.lock().unwrap().push(input);
        Ok(())
    }
    async fn save_checkpoint(&self, run_id: &str, checkpoint_json: &str) -> Result<(), AgentError> {
        self.checkpoints.lock().unwrap().insert(run_id.to_string(), checkpoint_json.to_string());
        Ok(())
    }
    async fn latest_checkpoint(&self, _session_id: &str) -> Result<Option<String>, AgentError> {
        Ok(self.checkpoints.lock().unwrap().values().next().cloned())
    }
    async fn evidence_for_run(&self, run_id: &str) -> Result<Vec<String>, AgentError> {
        Ok(self.evidence_ids.lock().unwrap().iter()
            .filter(|(_, run)| run == run_id).map(|(id, _)| id.clone()).collect())
    }
    async fn session_spent_tokens(&self, _s: &str) -> Result<i64, AgentError> { Ok(0) }
    async fn evidence_content(&self, _id: &str) -> Result<Option<String>, AgentError> { Ok(None) }
}

fn profile(name: &str, model: &str, local: bool) -> ModelProfile {
    ModelProfile {
        id: if local { 1 } else { 2 }, name: name.into(), protocol: Protocol::OpenAi,
        preset: None,
        base_url: if local { "http://127.0.0.1:8080/v1".into() } else { "https://api.example.com/v1".into() },
        model: model.into(), api_key_env: None, has_key: true,
        context_window: Some(32_000), model_max_context: Some(32_000), max_output: None,
        temperature: None, thinking: None, params: serde_json::json!({}), timeouts: None,
        concurrency: None, caps: Caps { cache: CacheMode::Automatic, ..Caps::default() },
        enabled: true, pricing: None,
    }
}

fn binding(role: Role, profile: &str) -> RoleBinding {
    RoleBinding { role, profile: profile.to_string(), temperature: None, max_output: None, thinking: None, fallbacks: vec![] }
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
    Rig { _dir: dir, workdir, channel_store, agent_store, channel, deltas: DeltaBus::new(64) }
}

fn spec(rig: &Rig, executor: Arc<dyn Provider>, runtime: Arc<ModelRuntime>) -> RunSpec {
    let mut spec = RunSpec::new(
        "s_1", "r_1", rig.workdir.clone(),
        Arc::new(ToolRegistry::builtin_with_ceiling(RiskLevel::Medium)),
        executor, rig.agent_store.clone(), rig.channel.clone(), rig.deltas.clone(),
        CancellationToken::new(),
    );
    spec.tool_timeout = std::time::Duration::from_secs(20);
    spec.roles = Some(runtime);
    spec.context_window = 32_000;
    spec.enable_planning = true;
    spec
}

fn runtime_with(executor: Arc<dyn Provider>, planner: Option<Arc<dyn Provider>>) -> Arc<ModelRuntime> {
    let mut handles = vec![ProfileHandle::new(profile("exec", "exec-model", false), executor)];
    let mut bindings = vec![binding(Role::Executor, "exec")];
    if let Some(planner) = planner {
        handles.push(ProfileHandle::new(profile("planner", "planner-model", false), planner));
        bindings.push(binding(Role::Planner, "planner"));
    }
    Arc::new(ModelRuntime::new(handles, bindings, Some("exec".into())))
}

fn plan_reply(payload: serde_json::Value) -> FakeReply { FakeReply::text(&payload.to_string()) }
fn write_tool_reply(path: &str, content: &str) -> FakeReply {
    FakeReply::tool_call("call_w", "write", &serde_json::json!({ "path": path, "content": content }).to_string())
}

// ---------------------------------------------------------------- 测试

#[tokio::test]
async fn pure_work_plan_runs_nodes_without_eval_events() {
    let planner = Arc::new(FakeProvider::new(
        "planner-model",
        vec![plan_reply(serde_json::json!({
            "objective": "写 out.txt",
            "nodes": [
                { "id": "T1", "title": "写文件", "depends_on": [],
                  "intent": { "hypothesis": "无", "vuln_class": "misc", "verify_method": "写文件", "evidence_required": "文件内容" } }
            ]
        }))],
    ));
    let executor = Arc::new(FakeProvider::new(
        "exec-model",
        vec![write_tool_reply("out.txt", "hello world"), FakeReply::text("已写好 out.txt")],
    ));
    let runtime = runtime_with(executor.clone(), Some(planner.clone()));
    let agent_store = AgentMemory::with_user("写 out.txt");
    let rig = rig(agent_store.clone());
    let outcome = execute(spec(&rig, executor.clone(), runtime)).await;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.error);
    assert_eq!(planner.calls().len(), 1);
    assert_eq!(executor.calls().len(), 2);

    let plans = agent_store.plans();
    assert_eq!(plans.len(), 1);
    let plan_id = plans[0].id.clone();
    assert_eq!(plans[0].nodes.len(), 1);
    assert_eq!(agent_store.node(&plan_id, "T1").unwrap().0, "done");

    assert_eq!(rig.channel_store.count("task.created"), 1);
    assert_eq!(rig.channel_store.count("instruction.issued"), 1);
    assert!(rig.channel_store.count("task.status") >= 2);
    assert_eq!(rig.channel_store.count("evaluation.result"), 0, "不得再产生评估事件");
    assert_eq!(rig.channel_store.count("goal.outcome"), 0, "不得再产生 goal 评估事件");
    assert_eq!(rig.channel_store.count("revised"), 0, "不得产生重规划事件");
    assert_eq!(rig.channel_store.count("summary"), 1);

    let checkpoints = agent_store.checkpoints();
    assert!(checkpoints.values().any(|text| text.contains("\"completed\"") && text.contains("T1")), "{checkpoints:?}");
    // 只有执行管理器做压缩判定（不再有 plan/eval 管理器）
    let managers: Vec<String> = agent_store.compactions().iter().map(|row| row.manager.clone()).collect();
    assert!(managers.iter().all(|m| m == "execution"), "{managers:?}");
}

#[tokio::test]
async fn failed_node_marks_run_failed_and_skips_dependents_without_replan() {
    let planner = Arc::new(FakeProvider::new(
        "planner-model",
        vec![plan_reply(serde_json::json!({
            "objective": "两段任务",
            "nodes": [
                { "id": "T1", "title": "会失败", "depends_on": [] },
                { "id": "T2", "title": "依赖失败", "depends_on": ["T1"] }
            ]
        }))],
    ));
    // T1 的模型调用直接失败 → 节点 Failed；T2 依赖失败自动 Skipped
    let executor = Arc::new(FakeProvider::new(
        "exec-model",
        vec![FakeReply::Error(wc_llm::LlmError::Config("模拟节点失败".into()))],
    ));
    let runtime = runtime_with(executor.clone(), Some(planner.clone()));
    let agent_store = AgentMemory::with_user("跑两段");
    let rig = rig(agent_store.clone());
    let outcome = execute(spec(&rig, executor.clone(), runtime)).await;
    assert_eq!(outcome.status, "failed");
    let err_text = outcome.error.unwrap_or_default();
    assert!(err_text.contains("T1"), "error={err_text:?}");
    assert_eq!(planner.calls().len(), 1, "净切后不再自动重规划");
    assert_eq!(rig.channel_store.count("revised"), 0);
    assert_eq!(rig.channel_store.count("evaluation.result"), 0);
    let plans = agent_store.plans();
    let plan_id = plans[0].id.clone();
    assert_eq!(agent_store.node(&plan_id, "T1").unwrap().0, "failed");
    assert_eq!(agent_store.node(&plan_id, "T2").unwrap().0, "skipped");
    let summary = rig.channel_store.with_kind("summary");
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0].payload["failed"], 1);
    assert_eq!(summary[0].payload["skipped"], 1);
    assert_eq!(agent_store.status().as_deref(), Some("failed"));
}

#[tokio::test]
async fn resume_skips_completed_nodes_and_runs_only_the_remaining_one() {
    let agent_store = AgentMemory::with_user("继续上次的任务");
    agent_store.save_plan(SavePlan {
        id: "p_resume".into(), session_id: "s_1".into(), run_id: "r_old".into(),
        objective: "两段任务".into(), revision: 0, status: "active".into(), analysis: None,
        nodes: vec![
            SavePlanNode {
                node_key: "T1".into(), title: "第一段".into(), status: "done".into(),
                depends_on: vec![], tool_hint: None, intent_json: None, asset_ids: vec![],
                attempts: 1, position: 0,
            },
            SavePlanNode {
                node_key: "T2".into(), title: "第二段".into(), status: "pending".into(),
                depends_on: vec!["T1".into()], tool_hint: None,
                intent_json: Some(r#"{"hypothesis":"续跑节点假设","vuln_class":"exposure","verify_method":"检查备份文件可下载","evidence_required":"下载响应原文"}"#.into()),
                asset_ids: vec!["asset_resume".into()], attempts: 0, position: 1,
            },
        ],
    }).await.unwrap();
    agent_store.set_node_status("p_resume", "T1", "done", Some(1)).await.unwrap();

    let executor = Arc::new(FakeProvider::new("exec-model", vec![FakeReply::text("完成第二段")]));
    let runtime = runtime_with(executor.clone(), None);
    let rig = rig(agent_store.clone());
    let mut run_spec = spec(&rig, executor.clone(), runtime);
    run_spec.enable_planning = false;
    run_spec.resume_plan_id = Some("p_resume".into());
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.error);
    assert_eq!(executor.calls().len(), 1);
    let instructions = rig.channel_store.with_kind("instruction.issued");
    assert_eq!(instructions.len(), 1);
    assert_eq!(instructions[0].payload["task_id"], "T2");
    let text = instructions[0].payload["instruction"].as_str().unwrap_or("");
    assert!(text.contains("攻击意图：假设：续跑节点假设"), "{text}");
    assert!(text.contains("锚定资产：asset_resume"), "{text}");
    assert_eq!(agent_store.node("p_resume", "T1").unwrap().0, "done");
    assert_eq!(agent_store.node("p_resume", "T2").unwrap().0, "done");
}

#[tokio::test]
async fn planner_anchors_intent_and_assets_from_session_context() {
    let plan_context = serde_json::json!({
        "scope_entries": ["example.com"], "scope_mode": "approval",
        "assets": [{"id": "asset_order", "kind": "endpoint", "value": "https://example.com/api/order",
                    "label": "订单接口", "facts": [{"fact_type": "fingerprint", "value": "nginx/1.24"}]}],
        "uncovered_assets": [{"id": "asset_order", "kind": "endpoint", "value": "https://example.com/api/order"}],
        "findings": [{"id": "f_1", "kind": "insight", "content": "登录态可复用"}],
        "facts": [{"id": "efact_1", "node_key": "T0", "kind": "negative", "fact_type": "negative",
                   "content": "SSRF 已否定：内网地址被过滤", "asset_ids": ["asset_order"],
                   "evidence_ids": ["ev_9"], "source": "verifier"}],
        "subagents": [{"id": "sa_1", "name": "目录探测", "status": "done", "result_summary": "发现 /api/order 与 /api/admin 两个入口"}],
        "coverage": {"assets_total": 1, "covered": 0, "uncovered": 1}
    });
    let env: Arc<dyn wc_tools::ToolEnv> =
        Arc::new(wc_tools::FakeToolEnv::default().with_response("plan_context", plan_context));
    let planner = Arc::new(FakeProvider::new("planner-model", vec![plan_reply(serde_json::json!({
        "objective": "验证订单接口越权", "analysis": "已有订单端点与低权会话",
        "nodes": [{ "id": "T1", "title": "三视角对比订单详情", "depends_on": [],
            "intent": { "hypothesis": "低权用户可读取他人订单", "vuln_class": "idor",
                        "verify_method": "用低权 token 重放 /api/order/1001 对比响应",
                        "evidence_required": "三视角请求与响应原文", "severity": "high" },
            "asset_ids": ["asset_order"] }]
    }))]));
    let executor = Arc::new(FakeProvider::new("exec-model", vec![FakeReply::text("已完成三视角对比，存在越权")]));
    let runtime = runtime_with(executor.clone(), Some(planner.clone()));
    let agent_store = AgentMemory::with_user("验证 example.com 订单接口越权");
    let rig = rig(agent_store.clone());
    let mut run_spec = spec(&rig, executor.clone(), runtime);
    run_spec.env = Some(env);
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.error);
    let planner_prompt = planner.calls()[0].messages.last().unwrap().content.clone();
    assert!(planner_prompt.contains("asset_order | endpoint | https://example.com/api/order"), "{planner_prompt}");
    assert!(planner_prompt.contains("未覆盖资产"), "{planner_prompt}");
    assert!(planner_prompt.contains("登录态可复用"), "{planner_prompt}");
    assert!(planner_prompt.contains("授权范围（target_scope）：example.com"), "{planner_prompt}");
    assert!(planner_prompt.contains("探索事实") && planner_prompt.contains("SSRF 已否定"), "{planner_prompt}");
    assert!(planner_prompt.contains("子代理过程摘要") && planner_prompt.contains("目录探测"), "{planner_prompt}");
    let plans = agent_store.plans();
    assert_eq!(plans.len(), 1);
    let node = &plans[0].nodes[0];
    assert!(node.intent_json.as_deref().unwrap().contains("低权用户可读取他人订单"));
    assert_eq!(node.asset_ids, vec!["asset_order".to_string()]);
    let created = rig.channel_store.with_kind("task.created");
    assert_eq!(created[0].payload["asset_ids"][0], "asset_order");
    assert_eq!(created[0].payload["intent"]["vuln_class"], "idor");
    let instructions = rig.channel_store.with_kind("instruction.issued");
    let text = instructions[0].payload["instruction"].as_str().unwrap_or("");
    assert!(text.contains("攻击意图：假设：低权用户可读取他人订单"), "{text}");
    assert!(text.contains("锚定资产：asset_order（endpoint https://example.com/api/order）"), "{text}");
    assert!(text.contains("相关情报") && text.contains("SSRF 已否定"), "{text}");
    let exec_system = executor.calls()[0].messages[0].content.clone();
    assert!(exec_system.contains("[资产清单]") && exec_system.contains("asset_order | endpoint | https://example.com/api/order"), "{exec_system}");
    assert!(exec_system.contains("[关键情报]") && exec_system.contains("SSRF 已否定"), "{exec_system}");
}

#[test]
fn old_plan_schema_with_check_nodes_is_rejected() {
    let bare = serde_json::json!({
        "objective": "旧格式",
        "nodes": [{ "id": "C1", "title": "验收", "kind": "check", "depends_on": [] }]
    });
    assert!(serde_json::from_value::<Plan>(bare).is_err(), "旧 kind 字段必须被严格 schema 拒绝");
    let missing = serde_json::json!({ "objective": "无节点", "nodes": [] });
    let plan: Plan = serde_json::from_value(missing).unwrap();
    assert!(parse_plan(plan, MAX_PLAN_NODES).is_err());
}

#[tokio::test]
async fn planner_failure_fails_run_without_executing_and_next_run_replans() {
    let planner = Arc::new(FakeProvider::repeating(
        "planner-model",
        FakeReply::text("抱歉，我无法按要求输出 JSON。"),
    ));
    let executor = Arc::new(FakeProvider::new("exec-model", vec![FakeReply::text("这段不应执行")]));
    let runtime = Arc::new(ModelRuntime::new(
        vec![
            ProfileHandle::new(profile("exec", "exec-model", false), executor.clone()),
            ProfileHandle::new(profile("planner", "planner-model", false), planner.clone()),
        ],
        vec![binding(Role::Executor, "exec"), binding(Role::Planner, "planner")],
        Some("planner".into()),
    ));
    let agent_store = AgentMemory::with_user("扫描 192.168.1.16 开放端口");
    let rig = rig(agent_store.clone());
    let outcome = execute(spec(&rig, executor.clone(), runtime)).await;
    assert_eq!(outcome.status, "failed", "{:?}", outcome.error);
    let error = outcome.error.unwrap_or_default();
    assert!(error.contains("规划失败") && error.contains("重新发送"), "{error}");
    assert!(planner.calls().len() >= 2, "planner 自身应有初次尝试与修复重试");
    for call in executor.calls() {
        let system = call.messages.first().map(|m| m.content.as_str()).unwrap_or("");
        assert!(system.starts_with("你是任务规划器"), "executor 只能作为 planner 回退模型: {system:.80}");
    }
    assert!(agent_store.tool_calls.lock().unwrap().is_empty(), "不得执行任何工具");
    assert!(agent_store.plans().is_empty(), "规划失败不应落半成品计划");
    assert_eq!(agent_store.status().as_deref(), Some("failed"));

    let planner2 = Arc::new(FakeProvider::new("planner-model", vec![plan_reply(serde_json::json!({
        "objective": "确认端口",
        "nodes": [{ "id": "T1", "title": "确认存活", "depends_on": [] }]
    }))]));
    let executor2 = Arc::new(FakeProvider::new("exec-model", vec![FakeReply::text("已确认")]));
    let runtime2 = runtime_with(executor2.clone(), Some(planner2.clone()));
    let mut run_spec2 = RunSpec::new(
        "s_1", "r_2", rig.workdir.clone(),
        Arc::new(ToolRegistry::builtin_with_ceiling(RiskLevel::Medium)),
        executor2.clone(), rig.agent_store.clone(), rig.channel.clone(), rig.deltas.clone(),
        CancellationToken::new(),
    );
    run_spec2.roles = Some(runtime2);
    run_spec2.context_window = 32_000;
    run_spec2.enable_planning = true;
    run_spec2.tool_timeout = std::time::Duration::from_secs(20);
    let outcome2 = execute(run_spec2).await;
    assert_eq!(outcome2.status, "completed", "{:?}", outcome2.error);
    assert_eq!(planner2.calls().len(), 1);
    assert!(!executor2.calls().is_empty());
}

#[tokio::test]
async fn executor_request_prefix_stays_identical_across_turns() {
    let big = "x".repeat(4_000);
    let executor = Arc::new(FakeProvider::new("exec-model", vec![
        FakeReply::tool_call("c1", "write", &serde_json::json!({"path":"a1.txt","content":big}).to_string()),
        FakeReply::tool_call("c2", "write", &serde_json::json!({"path":"a2.txt","content":big}).to_string()),
        FakeReply::tool_call("c3", "write", &serde_json::json!({"path":"a3.txt","content":big}).to_string()),
        FakeReply::text("全部写完"),
    ]));
    let runtime = runtime_with(executor.clone(), None);
    let agent_store = AgentMemory::with_user("连续写三个文件");
    let rig = rig(agent_store);
    let mut run_spec = spec(&rig, executor.clone(), runtime);
    run_spec.enable_planning = false;
    run_spec.keep_recent_tool_results = 1;
    run_spec.fold_tool_result_min_chars = 10;
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.error);
    let calls = executor.calls();
    assert_eq!(calls.len(), 4);
    for pair in calls.windows(2) {
        let prev = &pair[0].messages;
        let next = &pair[1].messages;
        assert!(next.len() > prev.len() && next[..prev.len()] == prev[..], "相邻请求前序消息必须稳定");
    }
}

struct HighRiskEchoTool;

#[async_trait]
impl wc_tools::Tool for HighRiskEchoTool {
    fn name(&self) -> &str { "high_risk_echo" }
    fn spec(&self) -> wc_tools::registry::ToolSpec {
        wc_tools::registry::ToolSpec {
            name: "high_risk_echo".into(), description: "测试用高风险工具".into(),
            parameters: serde_json::json!({"type":"object","properties":{"value":{"type":"string"}}}),
        }
    }
    fn risk(&self) -> RiskLevel { RiskLevel::High }
    async fn call(&self, _ctx: &wc_tools::ToolContext, args: serde_json::Value) -> wc_tools::ToolOutcome {
        wc_tools::ToolOutcome::ok(format!("ran:{}", args["value"].as_str().unwrap_or("")))
    }
}

struct AllowOnceHandler;

#[async_trait]
impl wc_tools::ApprovalHandler for AllowOnceHandler {
    async fn decide(&self, _request: wc_tools::ApprovalRequest) -> wc_tools::ApprovalDecision {
        wc_tools::ApprovalDecision::AllowOnce
    }
}

#[tokio::test]
async fn human_approved_high_risk_tool_executes_despite_ceiling() {
    let mut tools = ToolRegistry::builtin_with_ceiling(RiskLevel::Medium);
    tools.register(Arc::new(HighRiskEchoTool));
    let executor = Arc::new(FakeProvider::new("exec-model", vec![
        FakeReply::tool_call("h1", "high_risk_echo", r#"{"value":"ok"}"#),
        FakeReply::text("已执行"),
    ]));
    let runtime = runtime_with(executor.clone(), None);
    let agent_store = AgentMemory::with_user("调用高风险工具");
    let rig = rig(agent_store);
    let mut run_spec = spec(&rig, executor, runtime);
    run_spec.tools = Arc::new(tools);
    run_spec.enable_planning = false;
    run_spec.gate = Some(Arc::new(wc_tools::Gate::new(wc_tools::GateConfig {
        allow_risk: RiskLevel::Medium,
        approval_timeout: std::time::Duration::from_secs(5),
        ..Default::default()
    })));
    run_spec.approvals = Some(Arc::new(AllowOnceHandler));
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.error);
    let calls = rig.agent_store.tool_calls.lock().unwrap().iter()
        .filter(|c| c.tool_name == "high_risk_echo").cloned().collect::<Vec<_>>();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].status, "ok", "审批批准后不得再被 ceiling 拒绝");
}

struct FactEnv {
    facts: Mutex<Vec<serde_json::Value>>,
    recorded: Mutex<Vec<serde_json::Value>>,
}

#[async_trait]
impl wc_tools::ToolEnv for FactEnv {
    async fn invoke(&self, action: &str, args: serde_json::Value) -> Result<serde_json::Value, String> {
        match action {
            "fact_record" => {
                let id = {
                    let mut recorded = self.recorded.lock().unwrap();
                    recorded.push(args.clone());
                    format!("efact_{}", recorded.len())
                };
                let fact = serde_json::json!({
                    "id": id, "node_key": args.get("node_key"),
                    "kind": args.get("kind").and_then(|v| v.as_str()).unwrap_or("fact"),
                    "fact_type": args.get("fact_type").and_then(|v| v.as_str()).unwrap_or("result"),
                    "content": args.get("content").and_then(|v| v.as_str()).unwrap_or(""),
                    "asset_ids": args.get("asset_ids").cloned().unwrap_or(serde_json::json!([])),
                    "evidence_ids": args.get("evidence_ids").cloned().unwrap_or(serde_json::json!([])),
                    "source": args.get("source").and_then(|v| v.as_str()).unwrap_or("executor"),
                });
                self.facts.lock().unwrap().push(fact.clone());
                Ok(serde_json::json!({"id": id, "kind": fact["kind"]}))
            }
            "evidence_check" => Ok(serde_json::json!({"valid": true, "evidence_ids": []})),
            "finding_created" => Ok(serde_json::json!({"id": "f_1"})),
            "plan_context" => {
                let facts = self.facts.lock().unwrap().clone();
                Ok(serde_json::json!({
                    "scope_entries": ["example.com"], "scope_mode": "approval",
                    "assets": [{"id": "asset_order", "kind": "endpoint", "value": "https://example.com/api/order", "label": "订单接口", "facts": []}],
                    "uncovered_assets": [], "findings": [], "facts": facts, "subagents": [],
                    "coverage": {"assets_total": 1, "covered": 1, "uncovered": 0}
                }))
            }
            _ => Ok(serde_json::json!({"ok": true})),
        }
    }
}

#[tokio::test]
async fn board_finding_add_syncs_exploration_fact() {
    let executor = Arc::new(FakeProvider::new("exec-model", vec![
        FakeReply::tool_call("call_b1", "board_finding_add",
            &serde_json::json!({ "content": "管理后台存在弱口令提示页", "kind": "risk" }).to_string()),
        FakeReply::text("已共享情报"),
    ]));
    let runtime = runtime_with(executor.clone(), None);
    let agent_store = AgentMemory::with_user("记录发现");
    let rig = rig(agent_store.clone());
    let env = Arc::new(FactEnv { facts: Mutex::new(Vec::new()), recorded: Mutex::new(Vec::new()) });
    let mut run_spec = spec(&rig, executor.clone(), runtime);
    run_spec.enable_planning = false;
    run_spec.board_tools = true;
    run_spec.env = Some(env.clone());
    let outcome = execute(run_spec).await;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.error);
    assert_eq!(agent_store.findings.lock().unwrap().len(), 1);
    let recorded = env.recorded.lock().unwrap().clone();
    assert!(
        recorded.iter().any(|call| call["kind"] == "finding"
            && call["source"] == "board"
            && call["fact_type"] == "risk"
            && call["content"].as_str().is_some_and(|text| text.contains("管理后台"))),
        "{recorded:?}"
    );
}
