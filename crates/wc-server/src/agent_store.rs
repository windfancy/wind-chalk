//! `AgentStore` 的 SQLite 适配器。
//!
//! 放在 `wc-server` 是因为架构测试要求 `wc-store` 不依赖 `wc-agent`（§3.2 依赖方向）：
//! trait 定义在 `wc-agent`，实现放在同时看得见两边的这一层。

use std::sync::Arc;

use async_trait::async_trait;

use wc_agent::{
    AgentError, AgentStore, ApprovalDecisionRecord, EvidenceRef, MessageRecord, QueuedInputRecord,
    SaveCompaction, SaveEvidence, SavePlan, SavedPlan, SavedPlanNode, ToolCallStart, UsageEntry,
};
use wc_store::SqliteStore;

/// 基于 `SqliteStore` 的 agent 存储实现。
pub struct SqliteAgentStore {
    store: Arc<SqliteStore>,
    /// 证据落盘目录（`data/evidence/`）。
    evidence_dir: std::path::PathBuf,
}

impl SqliteAgentStore {
    pub fn new(store: Arc<SqliteStore>, evidence_dir: impl Into<std::path::PathBuf>) -> Self {
        Self {
            store,
            evidence_dir: evidence_dir.into(),
        }
    }
}

fn map_error(error: wc_store::StoreError) -> AgentError {
    match error {
        wc_store::StoreError::SessionNotFound(session) => AgentError::SessionNotFound(session),
        other => AgentError::Store(other.to_string()),
    }
}

#[async_trait]
impl AgentStore for SqliteAgentStore {
    async fn record_approval_decision(
        &self,
        record: ApprovalDecisionRecord,
    ) -> Result<(), AgentError> {
        self.store
            .insert_approval_decision(wc_store::NewApprovalDecision {
                approval_id: record.approval_id,
                session_id: record.session_id,
                run_id: record.run_id,
                tool_name: record.tool_name,
                args_hash: record.args_hash,
                risk: record.risk,
                rule_hit: record.rule_hit,
                decision: record.decision,
                decided_by: record.decided_by,
                reason: record.reason,
                details_json: record.details,
            })
            .await
            .map_err(map_error)?;
        let _ = self.store.prune_approval_decisions(2_000).await;
        Ok(())
    }

    async fn history(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<MessageRecord>, AgentError> {
        let rows = self
            .store
            .history(session_id, limit)
            .await
            .map_err(map_error)?;
        Ok(rows
            .into_iter()
            .map(|row| MessageRecord {
                id: row.id,
                channel_seq: row.channel_seq,
                role: row.role,
                content_json: row.content_json,
                provider: row.provider,
                model: row.model,
                agent_role: row.agent_role,
            })
            .collect())
    }

    async fn append_message(
        &self,
        session_id: &str,
        run_id: Option<&str>,
        role: &str,
        content_json: &str,
        provider: Option<&str>,
        model: Option<&str>,
        agent_role: Option<&str>,
    ) -> Result<MessageRecord, AgentError> {
        let row = self
            .store
            .append_message(
                session_id,
                run_id,
                role,
                content_json,
                provider,
                model,
                agent_role,
            )
            .await
            .map_err(map_error)?;
        Ok(MessageRecord {
            id: row.id,
            channel_seq: row.channel_seq,
            role: row.role,
            content_json: row.content_json,
            provider: row.provider,
            model: row.model,
            agent_role: row.agent_role,
        })
    }

    async fn append_queued_message(
        &self,
        session_id: &str,
        run_id: Option<&str>,
        role: &str,
        content_json: &str,
        queued_ids: &[i64],
    ) -> Result<MessageRecord, AgentError> {
        let row = self
            .store
            .append_message_and_consume(session_id, run_id, role, content_json, queued_ids)
            .await
            .map_err(map_error)?;
        Ok(MessageRecord {
            id: row.id,
            channel_seq: row.channel_seq,
            role: row.role,
            content_json: row.content_json,
            provider: row.provider,
            model: row.model,
            agent_role: row.agent_role,
        })
    }

    async fn set_run_status(
        &self,
        run_id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), AgentError> {
        self.store
            .set_run_status(run_id, status, error)
            .await
            .map_err(map_error)
    }

    async fn add_run_usage(&self, run_id: &str, tokens: i64, turns: i64) -> Result<(), AgentError> {
        self.store
            .add_run_usage(run_id, tokens, turns)
            .await
            .map_err(map_error)
    }

    async fn begin_tool_call(&self, start: ToolCallStart) -> Result<String, AgentError> {
        self.store
            .begin_tool_call(
                &start.call_id,
                &start.session_id,
                start.run_id.as_deref(),
                &start.tool_name,
                &start.args_json,
                &start.risk,
            )
            .await
            .map_err(map_error)
    }

    async fn finish_tool_call(
        &self,
        record_id: &str,
        status: &str,
        duration_ms: Option<i64>,
        approval_id: Option<&str>,
        evidence_id: Option<&str>,
    ) -> Result<(), AgentError> {
        self.store
            .finish_tool_call(record_id, status, duration_ms, approval_id, evidence_id)
            .await
            .map_err(map_error)
    }

    async fn take_queued_inputs(
        &self,
        session_id: &str,
        kinds: &[&str],
    ) -> Result<Vec<QueuedInputRecord>, AgentError> {
        let rows = self
            .store
            .take_queued_inputs(session_id, kinds)
            .await
            .map_err(map_error)?;
        Ok(rows
            .into_iter()
            .map(|row| QueuedInputRecord {
                id: row.id,
                kind: row.kind,
                content_json: row.content_json,
            })
            .collect())
    }

    async fn record_usage(&self, entry: UsageEntry) -> Result<(), AgentError> {
        self.store
            .record_usage(wc_store::UsageRecord {
                session_id: entry.session_id,
                run_id: entry.run_id,
                role: entry.role,
                profile_id: None,
                model: entry.model,
                input_tokens: entry.input_tokens,
                output_tokens: entry.output_tokens,
                cache_read_tokens: entry.cache_read_tokens,
                cache_creation_tokens: entry.cache_creation_tokens,
                cost_usd: entry.cost_usd,
                price_version: entry.price_version,
                status: entry.status,
                is_local: entry.is_local,
            })
            .await
            .map_err(map_error)
    }

    async fn save_plan(&self, plan: SavePlan) -> Result<(), AgentError> {
        self.store
            .save_plan(wc_store::NewPlan {
                id: plan.id,
                session_id: plan.session_id,
                run_id: plan.run_id,
                objective: plan.objective,
                revision: plan.revision,
                status: plan.status,
                analysis: plan.analysis,
                nodes: plan
                    .nodes
                    .into_iter()
                    .map(|node| wc_store::NewPlanNode {
                        node_key: node.node_key,
                        title: node.title,
                        status: node.status,
                        depends_on: node.depends_on,
                        tool_hint: node.tool_hint,
                        intent_json: node.intent_json,
                        asset_ids: node.asset_ids,
                        attempts: node.attempts,
                        position: node.position,
                    })
                    .collect(),
            })
            .await
            .map_err(map_error)
    }

    async fn set_plan_status(
        &self,
        plan_id: &str,
        status: &str,
        revision: i64,
    ) -> Result<(), AgentError> {
        self.store
            .set_plan_status(plan_id, status, revision)
            .await
            .map_err(map_error)
    }

    async fn set_node_status(
        &self,
        plan_id: &str,
        node_key: &str,
        status: &str,
        attempts: Option<i64>,
    ) -> Result<(), AgentError> {
        self.store
            .set_node_status(plan_id, node_key, status, attempts)
            .await
            .map_err(map_error)
    }

    async fn session_in_tree(
        &self,
        root_session_id: &str,
        candidate_session_id: &str,
    ) -> Result<bool, AgentError> {
        self.store
            .session_in_tree(root_session_id, candidate_session_id)
            .await
            .map_err(map_error)
    }

    async fn load_plan(&self, plan_id: &str) -> Result<Option<SavedPlan>, AgentError> {
        let row = self.store.load_plan(plan_id).await.map_err(map_error)?;
        Ok(row.map(|row| SavedPlan {
            id: row.id,
            session_id: row.session_id,
            objective: row.objective,
            revision: row.revision,
            status: row.status,
            analysis: row.analysis,
            nodes: row
                .nodes
                .into_iter()
                .map(|node| SavedPlanNode {
                    node_key: node.node_key,
                    title: node.title,
                    status: node.status,
                    depends_on: node.depends_on,
                    tool_hint: node.tool_hint,
                    intent_json: node.intent_json,
                    asset_ids: node.asset_ids,
                    attempts: node.attempts,
                    position: node.position,
                })
                .collect(),
        }))
    }

    async fn save_evidence(&self, input: SaveEvidence) -> Result<EvidenceRef, AgentError> {
        // 证据落到会话所属工作空间：`<workspace>/sessions/<session_id>/evidence/<sha256>`。
        let evidence_dir = crate::workspaces::evidence_dir_for_session(
            &self.store,
            &input.session_id,
            &self.evidence_dir,
        )
        .await;
        let row = self
            .store
            .write_evidence(
                &evidence_dir,
                wc_store::NewEvidence {
                    session_id: input.session_id,
                    run_id: input.run_id,
                    tool_call_id: input.tool_call_id,
                    node_key: input.node_key,
                    kind: input.kind,
                    bytes: input.bytes,
                    mime: input.mime,
                    meta_json: input.meta_json,
                },
            )
            .await
            .map_err(map_error)?;
        Ok(EvidenceRef {
            id: row.id,
            sha256: row.sha256,
            bytes: row.bytes,
        })
    }

    async fn attach_tool_evidence(
        &self,
        tool_call_id: &str,
        evidence_id: &str,
    ) -> Result<(), AgentError> {
        self.store
            .attach_tool_evidence(tool_call_id, evidence_id)
            .await
            .map_err(map_error)
    }

    async fn record_compaction(&self, input: SaveCompaction) -> Result<(), AgentError> {
        self.store
            .record_compaction(wc_store::NewCompaction {
                session_id: input.session_id,
                run_id: input.run_id,
                manager: input.manager,
                threshold: input.threshold,
                tokens_before: input.tokens_before,
                tokens_after: input.tokens_after,
                messages_before: input.messages_before,
                messages_after: input.messages_after,
                status: input.status,
                reason: input.reason,
            })
            .await
            .map_err(map_error)
    }

    async fn save_checkpoint(&self, run_id: &str, checkpoint_json: &str) -> Result<(), AgentError> {
        self.store
            .save_checkpoint(run_id, checkpoint_json)
            .await
            .map_err(map_error)
    }

    async fn latest_checkpoint(&self, session_id: &str) -> Result<Option<String>, AgentError> {
        self.store
            .latest_checkpoint(session_id)
            .await
            .map_err(map_error)
    }

    async fn evidence_for_run(&self, run_id: &str) -> Result<Vec<String>, AgentError> {
        self.store
            .evidence_ids_for_run(run_id)
            .await
            .map_err(map_error)
    }

    async fn evidence_content(&self, evidence_id: &str) -> Result<Option<String>, AgentError> {
        let Some(row) = self
            .store
            .get_evidence(evidence_id)
            .await
            .map_err(map_error)?
        else {
            return Ok(None);
        };
        // 新行 path 为绝对物理路径；旧行相对 `evidence/<sha256>` 回落 evidence_dir。
        let path = {
            let candidate = std::path::Path::new(row.path.trim());
            if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                self.evidence_dir.join(&row.sha256)
            }
        };
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(_) => return Ok(None),
        };
        let clipped: String = String::from_utf8_lossy(&bytes)
            .chars()
            .take(8_000)
            .collect();
        Ok(Some(clipped))
    }

    async fn session_spent_tokens(&self, session_id: &str) -> Result<i64, AgentError> {
        self.store
            .session_spent_tokens(session_id)
            .await
            .map_err(map_error)
    }

    // ---------------- 任务白板 ----------------

    async fn board_list_tasks(
        &self,
        session_id: &str,
    ) -> Result<Vec<wc_agent::board::BoardTask>, AgentError> {
        let rows = self
            .store
            .list_board_tasks(session_id)
            .await
            .map_err(map_error)?;
        Ok(rows.into_iter().map(board_task_to_agent).collect())
    }

    async fn board_create_task(
        &self,
        task: wc_agent::board::NewBoardTask,
    ) -> Result<Option<wc_agent::board::BoardTask>, AgentError> {
        let created = self
            .store
            .create_board_task(wc_store::NewBoardTask {
                session_id: task.session_id,
                run_id: task.run_id,
                plan_node_key: task.plan_node_key,
                title: task.title,
                description: task.description,
                acceptance: task.acceptance,
                status: task.status,
                owner: task.owner,
                priority: task.priority,
                created_by: task.created_by,
            })
            .await
            .map_err(map_error)?;
        Ok(Some(board_task_to_agent(created)))
    }

    async fn board_update_task(
        &self,
        id: &str,
        patch: wc_agent::board::BoardTaskPatch,
    ) -> Result<Option<wc_agent::board::BoardTask>, AgentError> {
        let updated = self
            .store
            .update_board_task(
                id,
                wc_store::BoardTaskPatch {
                    title: patch.title,
                    description: patch.description,
                    acceptance: patch.acceptance,
                    status: patch.status,
                    owner: patch.owner,
                    priority: patch.priority,
                    result_summary: patch.result_summary,
                    review_note: patch.review_note,
                    position: patch.position,
                },
            )
            .await
            .map_err(map_error)?;
        Ok(updated.map(board_task_to_agent))
    }

    async fn board_list_findings(
        &self,
        session_id: &str,
    ) -> Result<Vec<wc_agent::board::BoardFinding>, AgentError> {
        let rows = self
            .store
            .list_board_findings(session_id)
            .await
            .map_err(map_error)?;
        Ok(rows.into_iter().map(board_finding_to_agent).collect())
    }

    async fn board_list_facts(
        &self,
        session_id: &str,
    ) -> Result<Vec<wc_agent::board::ExplorationFact>, AgentError> {
        let rows = self
            .store
            .list_exploration_facts(session_id, 100)
            .await
            .map_err(map_error)?;
        Ok(rows
            .into_iter()
            .map(|row| wc_agent::board::ExplorationFact {
                id: row.id,
                node_key: row.node_key,
                kind: row.kind,
                fact_type: row.fact_type,
                content: row.content,
                asset_ids: row.asset_ids,
                evidence_ids: row.evidence_ids,
                source: row.source,
                created_at: row.created_at,
            })
            .collect())
    }

    async fn board_add_finding(
        &self,
        finding: wc_agent::board::NewBoardFinding,
    ) -> Result<Option<wc_agent::board::BoardFinding>, AgentError> {
        let created = self
            .store
            .add_board_finding(wc_store::NewBoardFinding {
                session_id: finding.session_id,
                run_id: finding.run_id,
                task_id: finding.task_id,
                kind: finding.kind,
                content: finding.content,
                source: finding.source,
            })
            .await
            .map_err(map_error)?;
        Ok(Some(board_finding_to_agent(created)))
    }

    async fn board_sync_plan_task(
        &self,
        session_id: &str,
        run_id: Option<&str>,
        node_key: &str,
        title: &str,
        description: Option<&str>,
        status: &str,
        owner: Option<&str>,
        position: i64,
    ) -> Result<Option<wc_agent::board::BoardTask>, AgentError> {
        let task = self
            .store
            .sync_plan_board_task(
                session_id,
                run_id,
                node_key,
                title,
                description,
                None,
                owner,
                position,
                status,
            )
            .await
            .map_err(map_error)?;
        Ok(Some(board_task_to_agent(task)))
    }

    async fn board_set_task_status_by_node(
        &self,
        session_id: &str,
        node_key: &str,
        status: &str,
        result_summary: Option<&str>,
        review_note: Option<&str>,
    ) -> Result<(), AgentError> {
        self.store
            .set_board_task_status_by_node(
                session_id,
                node_key,
                status,
                result_summary,
                review_note,
            )
            .await
            .map_err(map_error)
    }
}

fn board_task_to_agent(row: wc_store::BoardTask) -> wc_agent::board::BoardTask {
    wc_agent::board::BoardTask {
        id: row.id,
        session_id: row.session_id,
        run_id: row.run_id,
        plan_node_key: row.plan_node_key,
        title: row.title,
        description: row.description,
        acceptance: row.acceptance,
        status: row.status,
        owner: row.owner,
        priority: row.priority,
        result_summary: row.result_summary,
        review_note: row.review_note,
        created_by: row.created_by,
        created_at: row.created_at,
        updated_at: row.updated_at,
        position: row.position,
    }
}

fn board_finding_to_agent(row: wc_store::BoardFinding) -> wc_agent::board::BoardFinding {
    wc_agent::board::BoardFinding {
        id: row.id,
        session_id: row.session_id,
        run_id: row.run_id,
        task_id: row.task_id,
        kind: row.kind,
        content: row.content,
        source: row.source,
        created_at: row.created_at,
    }
}
