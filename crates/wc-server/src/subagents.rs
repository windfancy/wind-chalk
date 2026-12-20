//! 子代理模式（服务层）：子会话承载 + 子代理编排 / 并发限制 / 结果回写任务白板 / API。
//!
//! - 每个子代理 = 独立子会话（`sessions.kind='subagent'`）+ 独立 run，复用消息/通道/审批/回放/evidence；
//! - 与父会话共享 cwd、任务白板（root_session_id）、关键情报 findings、记忆（召回）；
//! - `subagents.auto`：planner 的计划 work 节点依赖满足时由 runner 自动并发派生。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};

use wc_agent::SubagentHandler;
use wc_agent::subagents::{
    CANCEL_SUBAGENT_TOOL, GET_SUBAGENT_RESULT_TOOL, GET_SUBAGENT_TRACE_TOOL, LIST_SUBAGENTS_TOOL,
    SEARCH_SUBAGENT_TRACES_TOOL, SPAWN_SUBAGENT_TOOL, STEER_SUBAGENT_TOOL, SubagentResult,
    SubagentSpawnRequest,
};
use wc_core::{Channel, NewChannelMessage};
use wc_store::{
    BoardTaskPatch, NewBoardFinding, NewBoardTask, NewSubagent, SubagentPatch, SubagentRow,
};

use crate::error::HttpError;
use crate::state::AppState;

/// 子代理运行完成回传（由 spawn_run 在运行结束时发送）。
#[derive(Debug, Clone)]
pub struct RunCompletion {
    pub status: String,
    pub error: Option<String>,
    pub turns: usize,
    pub tokens: u64,
}

/// 子代理运行上下文（传给 api::spawn_run 的覆盖项）。
pub struct SubagentRunContext {
    pub subagent_id: String,
    pub root_session_id: String,
    pub depth: u32,
    pub max_turns: Option<usize>,
    pub max_tokens: Option<u64>,
    pub timeout_seconds: Option<u64>,
    pub completion: Option<tokio::sync::oneshot::Sender<RunCompletion>>,
}

struct LimiterState {
    running_by_root: HashMap<String, usize>,
}

/// 子代理运行时：并发槽位（按根会话）+ 等待者（watch 通知）。
pub struct SubagentRuntime {
    limiter: Mutex<LimiterState>,
    notify: Notify,
    waiters: Mutex<HashMap<String, watch::Sender<Option<SubagentResult>>>>,
}

impl Default for SubagentRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl SubagentRuntime {
    pub fn new() -> Self {
        Self {
            limiter: Mutex::new(LimiterState {
                running_by_root: HashMap::new(),
            }),
            notify: Notify::new(),
            waiters: Mutex::new(HashMap::new()),
        }
    }

    fn register_waiter(&self, id: &str) {
        if let Ok(mut waiters) = self.waiters.lock() {
            waiters
                .entry(id.to_string())
                .or_insert_with(|| watch::channel(None).0);
        }
    }

    fn subscribe(&self, id: &str) -> Option<watch::Receiver<Option<SubagentResult>>> {
        self.waiters
            .lock()
            .ok()
            .and_then(|waiters| waiters.get(id).map(watch::Sender::subscribe))
    }

    fn resolve(&self, id: &str, result: SubagentResult) {
        if let Ok(waiters) = self.waiters.lock()
            && let Some(sender) = waiters.get(id)
        {
            let _ = sender.send(Some(result));
        }
    }
}

/// 并发槽位获取（按根会话限流，超出排队）。
async fn acquire_slot(runtime: &Arc<SubagentRuntime>, root: &str, max_concurrent: usize) {
    let max_concurrent = max_concurrent.max(1);
    loop {
        let notified = runtime.notify.notified();
        {
            let mut state = runtime
                .limiter
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let count = state.running_by_root.get(root).copied().unwrap_or(0);
            if count < max_concurrent {
                state.running_by_root.insert(root.to_string(), count + 1);
                return;
            }
        }
        notified.await;
    }
}

fn release_slot(runtime: &Arc<SubagentRuntime>, root: &str) {
    if let Ok(mut state) = runtime.limiter.lock()
        && let Some(count) = state.running_by_root.get_mut(root)
    {
        *count = count.saturating_sub(1);
        if *count == 0 {
            state.running_by_root.remove(root);
        }
    }
    runtime.notify.notify_waiters();
}

/// 构造子代理编排回调（给 runner / spawn_run 用）。
pub(crate) fn build_handler(
    state: &Arc<AppState>,
    root_session_id: &str,
    parent_run_id: Option<String>,
    caller_child_session_id: String,
    depth: u32,
) -> Arc<dyn SubagentHandler> {
    Arc::new(ServerSubagentHandler {
        state: state.clone(),
        root_session_id: root_session_id.to_string(),
        parent_run_id,
        caller_child_session_id,
        depth,
    })
}

struct ServerSubagentHandler {
    state: Arc<AppState>,
    root_session_id: String,
    parent_run_id: Option<String>,
    caller_child_session_id: String,
    depth: u32,
}

pub(crate) struct SpawnSubagentArgs {
    pub root_session_id: String,
    pub parent_run_id: Option<String>,
    pub depth: u32,
    pub task_id: Option<String>,
    pub node_key: Option<String>,
    pub title: String,
    pub instruction: String,
    pub acceptance: Option<String>,
    pub role: Option<String>,
    pub max_turns: Option<u32>,
}

fn terminal_status(status: &str) -> bool {
    matches!(status, "done" | "failed" | "cancelled")
}

fn summarize_text(text: &str, max: usize) -> String {
    let compact = text.trim().replace(['\r', '\n'], " ");
    if compact.chars().count() <= max {
        compact
    } else {
        let mut out: String = compact.chars().take(max).collect();
        out.push('…');
        out
    }
}

fn result_from_row(row: &SubagentRow) -> SubagentResult {
    SubagentResult {
        id: row.id.clone(),
        status: row.status.clone(),
        result_summary: row.result_summary.clone(),
        error: row.error.clone(),
        task_id: row.task_id.clone(),
    }
}

fn publish_event(
    state: &AppState,
    root_session_id: &str,
    parent_run_id: Option<&str>,
    kind: &str,
    payload: Value,
) {
    let mut message = NewChannelMessage::new(
        root_session_id,
        Channel::Execution,
        kind,
        "subagent_manager",
        payload,
    );
    if let Some(run_id) = parent_run_id {
        message = message.with_run(run_id);
    }
    let _ = state.writer.publish(message);
}

fn settings_err(error: HttpError) -> String {
    error.0.message.clone()
}

/// 派生子代理（供 API 与子代理工具共用）。
pub(crate) async fn spawn_subagent(
    state: &Arc<AppState>,
    args: SpawnSubagentArgs,
) -> Result<SubagentRow, String> {
    let settings = crate::api::settings_map(state)
        .await
        .map_err(settings_err)?;
    let enabled =
        wc_core::settings::bool_or(settings.get("subagents.enabled"), "subagents.enabled");
    if !enabled {
        return Err("子代理模式已关闭（subagents.enabled=false）".to_string());
    }
    let max_depth = wc_core::settings::int_or(
        settings.get("subagents.max_depth"),
        "subagents.max_depth",
    )
    .max(0) as u32;
    if args.depth == 0 || args.depth > max_depth {
        return Err(format!("已达到子代理最大嵌套深度（max_depth={max_depth}）"));
    }
    let max_per_session = wc_core::settings::int_or(
        settings.get("subagents.max_per_session"),
        "subagents.max_per_session",
    )
    .max(1) as usize;
    let existing = state
        .store
        .list_subagents(&args.root_session_id)
        .await
        .map_err(|error| error.to_string())?;
    if existing.len() >= max_per_session {
        return Err(format!(
            "当前会话子代理数量已达上限（max_per_session={max_per_session}）"
        ));
    }
    let root = state
        .store
        .get_session(&args.root_session_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("根会话不存在: {}", args.root_session_id))?;
    let instruction = args.instruction.trim().to_string();
    if instruction.is_empty() {
        return Err("子代理指令不能为空".to_string());
    }
    let title = {
        let trimmed = args.title.trim();
        if trimmed.is_empty() {
            summarize_text(&instruction, 40)
        } else {
            trimmed.to_string()
        }
    };
    let role = args
        .role
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("executor")
        .to_string();
    let cwd = root.cwd.clone();

    // 关联或创建白板任务
    let mut task_id = args.task_id.clone();
    if let Some(id) = &task_id {
        let task = state
            .store
            .get_board_task(id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("任务不存在: {id}"))?;
        if task.session_id != args.root_session_id {
            return Err("任务不属于当前根会话".to_string());
        }
    } else if let Some(node_key) = args.node_key.as_deref() {
        let tasks = state
            .store
            .list_board_tasks(&args.root_session_id)
            .await
            .map_err(|error| error.to_string())?;
        task_id = tasks
            .into_iter()
            .find(|task| task.plan_node_key.as_deref() == Some(node_key))
            .map(|task| task.id);
    }
    let task_id = match task_id {
        Some(id) => id,
        None => {
            let task = state
                .store
                .create_board_task(NewBoardTask {
                    session_id: args.root_session_id.clone(),
                    run_id: args.parent_run_id.clone(),
                    plan_node_key: args.node_key.clone(),
                    title: title.clone(),
                    description: Some(instruction.clone()),
                    acceptance: args.acceptance.clone(),
                    status: Some("dispatched".to_string()),
                    owner: Some(role.clone()),
                    priority: 0,
                    created_by: Some("subagent".to_string()),
                })
                .await
                .map_err(|error| error.to_string())?;
            task.id
        }
    };

    let child_session_id = wc_core::ids::new_id("s");
    state
        .store
        .create_subagent_session(
            &child_session_id,
            Some(&title),
            cwd.as_deref(),
            &args.root_session_id,
            &role,
        )
        .await
        .map_err(|error| error.to_string())?;
    let subagent_id = wc_core::ids::new_id("sub");
    let default_max_turns = wc_core::settings::int_or(
        settings.get("subagents.max_turns"),
        "subagents.max_turns",
    )
    .max(1) as i64;
    let max_turns = args
        .max_turns
        .map(|value| i64::from(value.max(1)))
        .unwrap_or(default_max_turns);
    let row = state
        .store
        .create_subagent(NewSubagent {
            id: subagent_id.clone(),
            root_session_id: args.root_session_id.clone(),
            child_session_id: child_session_id.clone(),
            parent_run_id: args.parent_run_id.clone(),
            task_id: Some(task_id.clone()),
            name: title.clone(),
            role: role.clone(),
            profile: None,
            instruction: instruction.clone(),
            depth: i64::from(args.depth),
            max_turns: Some(max_turns),
            max_tokens: None,
        })
        .await
        .map_err(|error| error.to_string())?;
    state.subagents.register_waiter(&subagent_id);
    publish_event(
        state,
        &args.root_session_id,
        args.parent_run_id.as_deref(),
        "subagent.spawned",
        json!({
            "subagent_id": subagent_id,
            "child_session_id": child_session_id,
            "task_id": task_id,
            "name": title,
            "role": role,
            "depth": args.depth,
            "status": "queued",
        }),
    );
    tracing::info!(
        root_session = %args.root_session_id,
        subagent = %subagent_id,
        child_session = %child_session_id,
        depth = args.depth,
        "子代理已创建（queued）"
    );

    let state_clone = state.clone();
    let runtime = state.subagents.clone();
    let root_session_id = args.root_session_id.clone();
    let parent_run_id = args.parent_run_id.clone();
    let max_concurrent = wc_core::settings::int_or(
        settings.get("subagents.max_concurrent"),
        "subagents.max_concurrent",
    )
    .max(1) as usize;
    let timeout_seconds = wc_core::settings::int_or(
        settings.get("subagents.timeout_seconds"),
        "subagents.timeout_seconds",
    )
    .max(1) as u64;
    let row_name = row.name.clone();
    tokio::spawn(async move {
        // 排队等并发槽位
        acquire_slot(&runtime, &root_session_id, max_concurrent).await;
        // 排队期间可能已被取消
        if let Ok(Some(current)) = state_clone.store.get_subagent(&subagent_id).await
            && terminal_status(&current.status)
        {
            release_slot(&runtime, &root_session_id);
            return;
        }
        let started_now = wc_core::clock::now_rfc3339();
        let _ = state_clone
            .store
            .update_subagent(
                &subagent_id,
                SubagentPatch {
                    status: Some("running".to_string()),
                    started_at: Some(started_now),
                    ..Default::default()
                },
            )
            .await;
        publish_event(
            &state_clone,
            &root_session_id,
            parent_run_id.as_deref(),
            "subagent.status",
            json!({ "subagent_id": subagent_id, "status": "running", "task_id": task_id }),
        );
        // 更新白板任务为进行中
        let _ = state_clone
            .store
            .update_board_task(
                &task_id,
                BoardTaskPatch {
                    status: Some("in_progress".to_string()),
                    owner: Some(role.clone()),
                    ..Default::default()
                },
            )
            .await;

        let outcome = run_child(
            state_clone.clone(),
            runtime.clone(),
            ChildRunArgs {
                root_session_id: root_session_id.clone(),
                parent_run_id: parent_run_id.clone(),
                subagent_id: subagent_id.clone(),
                child_session_id: child_session_id.clone(),
                instruction: instruction.clone(),
                depth: args.depth,
                max_turns: Some(max_turns as usize),
                max_tokens: None,
                timeout_seconds: Some(timeout_seconds),
            },
        )
        .await;

        // 读取子会话最后的助手消息作为结果概要
        let summary = match outcome.result_summary {
            Some(text) if !text.trim().is_empty() => summarize_text(&text, 1200),
            _ => {
                let history = state_clone
                    .store
                    .history(&child_session_id, 30)
                    .await
                    .unwrap_or_default();
                history
                    .iter()
                    .rev()
                    .filter(|row| row.role == "assistant")
                    .map(|row| wc_agent::MessageContent::from_json(&row.content_json).text)
                    .find(|text| !text.trim().is_empty())
                    .map(|text| summarize_text(&text, 1200))
                    .unwrap_or_default()
            }
        };
        let final_status = match outcome.status.as_str() {
            "completed" => "done",
            "cancelled" => "cancelled",
            _ => "failed",
        };
        let ended_now = wc_core::clock::now_rfc3339();
        let error_text = if final_status == "done" {
            None
        } else {
            Some(
                outcome
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("运行结束状态：{}", outcome.status)),
            )
        };
        let _ = state_clone
            .store
            .update_subagent(
                &subagent_id,
                SubagentPatch {
                    status: Some(final_status.to_string()),
                    result_summary: if summary.is_empty() {
                        None
                    } else {
                        Some(summary.clone())
                    },
                    error: error_text.clone(),
                    ended_at: Some(ended_now),
                    ..Default::default()
                },
            )
            .await;
        // 回写白板任务：done → review（提交验收）；失败/取消 → failed
        let board_status = if final_status == "done" {
            "review"
        } else {
            "failed"
        };
        let review_note = if final_status == "done" {
            format!(
                "子代理 {} 执行完成：{}",
                row_name,
                summarize_text(&summary, 300)
            )
        } else {
            format!(
                "子代理 {} {}：{}",
                row_name,
                final_status,
                error_text.clone().unwrap_or_default()
            )
        };
        let _ = state_clone
            .store
            .update_board_task(
                &task_id,
                BoardTaskPatch {
                    status: Some(board_status.to_string()),
                    result_summary: (!summary.is_empty()).then(|| summary.clone()),
                    review_note: Some(review_note.clone()),
                    ..Default::default()
                },
            )
            .await;
        let finding_content = if summary.is_empty() {
            format!(
                "子代理「{}」{}：{}",
                row_name,
                final_status,
                error_text.clone().unwrap_or_default()
            )
        } else {
            format!("子代理「{}」结果概要：{}", row_name, summary)
        };
        let _ = state_clone
            .store
            .add_board_finding(NewBoardFinding {
                session_id: root_session_id.clone(),
                run_id: parent_run_id.clone(),
                task_id: Some(task_id.clone()),
                kind: Some("result_summary".to_string()),
                content: summarize_text(&finding_content, 1200),
                source: Some(format!("subagent:{subagent_id}")),
            })
            .await;
        if final_status != "done" {
            let _ = state_clone
                .store
                .add_board_finding(NewBoardFinding {
                    session_id: root_session_id.clone(),
                    run_id: parent_run_id.clone(),
                    task_id: Some(task_id.clone()),
                    kind: Some("execution_error".to_string()),
                    content: format!(
                        "子代理「{}」执行失败（{}）：{}",
                        row_name,
                        final_status,
                        error_text.clone().unwrap_or_default()
                    ),
                    source: Some(format!("subagent:{subagent_id}")),
                })
                .await;
        }
        publish_event(
            &state_clone,
            &root_session_id,
            parent_run_id.as_deref(),
            "subagent.finished",
            json!({
                "subagent_id": subagent_id,
                "child_session_id": child_session_id,
                "task_id": task_id,
                "status": final_status,
                "result_summary": summary,
                "error": error_text,
                "turns": outcome.turns,
                "tokens": outcome.tokens,
            }),
        );
        tracing::info!(
            root_session = %root_session_id,
            subagent = %subagent_id,
            status = final_status,
            turns = outcome.turns,
            tokens = outcome.tokens,
            "子代理结束"
        );
        runtime.resolve(
            &subagent_id,
            SubagentResult {
                id: subagent_id.clone(),
                status: final_status.to_string(),
                result_summary: (!summary.is_empty()).then_some(summary),
                error: error_text,
                task_id: Some(task_id.clone()),
            },
        );
        release_slot(&runtime, &root_session_id);
    });
    Ok(row)
}

struct ChildRunArgs {
    root_session_id: String,
    parent_run_id: Option<String>,
    subagent_id: String,
    child_session_id: String,
    instruction: String,
    depth: u32,
    max_turns: Option<usize>,
    max_tokens: Option<u64>,
    timeout_seconds: Option<u64>,
}

struct ChildRunOutcome {
    status: String,
    error: Option<String>,
    turns: usize,
    tokens: u64,
    result_summary: Option<String>,
}

async fn run_child(
    state: Arc<AppState>,
    _runtime: Arc<SubagentRuntime>,
    args: ChildRunArgs,
) -> ChildRunOutcome {
    let settings = match crate::api::settings_map(&state).await {
        Ok(settings) => settings,
        Err(error) => {
            return ChildRunOutcome {
                status: "failed".to_string(),
                error: Some(format!("读取设置失败: {}", error.0.message)),
                turns: 0,
                tokens: 0,
                result_summary: None,
            };
        }
    };
    let run = match state
        .store
        .create_run(&args.child_session_id, &args.instruction)
        .await
    {
        Ok(Some(run)) => run,
        Ok(None) => {
            return ChildRunOutcome {
                status: "failed".to_string(),
                error: Some("子会话已有活动运行".to_string()),
                turns: 0,
                tokens: 0,
                result_summary: None,
            };
        }
        Err(error) => {
            return ChildRunOutcome {
                status: "failed".to_string(),
                error: Some(format!("创建子运行失败: {error}")),
                turns: 0,
                tokens: 0,
                result_summary: None,
            };
        }
    };
    let content = wc_agent::MessageContent::text(args.instruction.clone());
    if let Err(error) = state
        .store
        .append_message(
            &args.child_session_id,
            Some(&run.id),
            "user",
            &content.to_json(),
            None,
            None,
            None,
        )
        .await
    {
        return ChildRunOutcome {
            status: "failed".to_string(),
            error: Some(format!("写入子会话消息失败: {error}")),
            turns: 0,
            tokens: 0,
            result_summary: None,
        };
    }
    let runtime = match crate::api::load_runtime(&state, Some(&args.root_session_id)).await {
        Ok(runtime) => runtime,
        Err(error) => {
            let message = format!("加载模型运行时失败: {}", error.0.message);
            let _ = state
                .store
                .set_run_status(&run.id, "failed", Some(&message))
                .await;
            return ChildRunOutcome {
                status: "failed".to_string(),
                error: Some(message),
                turns: 0,
                tokens: 0,
                result_summary: None,
            };
        }
    };
    let Some(provider) = runtime.executor_provider() else {
        let message = "没有可用的 executor 模型".to_string();
        let _ = state
            .store
            .set_run_status(&run.id, "failed", Some(&message))
            .await;
        return ChildRunOutcome {
            status: "failed".to_string(),
            error: Some(message),
            turns: 0,
            tokens: 0,
            result_summary: None,
        };
    };
    let child = match state.store.get_session(&args.child_session_id).await {
        Ok(Some(session)) => session,
        _ => {
            return ChildRunOutcome {
                status: "failed".to_string(),
                error: Some("子会话不存在".to_string()),
                turns: 0,
                tokens: 0,
                result_summary: None,
            };
        }
    };
    let workdir = match child
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .map(std::path::PathBuf::from)
    {
        Some(path) if path.is_dir() => path,
        _ => std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
    };
    let (tx, rx) = tokio::sync::oneshot::channel::<RunCompletion>();
    let ctx = SubagentRunContext {
        subagent_id: args.subagent_id.clone(),
        root_session_id: args.root_session_id.clone(),
        depth: args.depth,
        max_turns: args.max_turns,
        max_tokens: args.max_tokens,
        timeout_seconds: args.timeout_seconds,
        completion: Some(tx),
    };
    crate::api::spawn_run(
        &state,
        &args.child_session_id,
        &run.id,
        workdir,
        provider,
        runtime,
        settings,
        None,
        0,
        state
            .store
            .get_session_target_scope(&args.root_session_id)
            .await
            .unwrap_or(None),
        Some(ctx),
    );
    let completion = match tokio::time::timeout(
        Duration::from_secs(args.timeout_seconds.unwrap_or(600) + 60),
        rx,
    )
    .await
    {
        Ok(Ok(completion)) => completion,
        Ok(Err(_)) => RunCompletion {
            status: "failed".to_string(),
            error: Some("子代理运行未返回结果".to_string()),
            turns: 0,
            tokens: 0,
        },
        Err(_) => {
            let _ = state.runs.cancel(&args.child_session_id);
            RunCompletion {
                status: "failed".to_string(),
                error: Some("等待子代理运行超时".to_string()),
                turns: 0,
                tokens: 0,
            }
        }
    };
    let _ = args.parent_run_id;
    ChildRunOutcome {
        status: completion.status,
        error: completion.error,
        turns: completion.turns,
        tokens: completion.tokens,
        result_summary: None,
    }
}

fn parse_args(args_json: &str) -> Value {
    if args_json.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(args_json).unwrap_or_else(|_| json!({}))
    }
}

async fn wait_for_subagent(
    state: &Arc<AppState>,
    subagent_id: &str,
) -> Result<SubagentResult, String> {
    let row = state
        .store
        .get_subagent(subagent_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("子代理不存在: {subagent_id}"))?;
    if terminal_status(&row.status) {
        return Ok(result_from_row(&row));
    }
    let rx = state.subagents.subscribe(subagent_id);
    // 订阅后再读一次，避免「刚结束」竞态
    let row = state
        .store
        .get_subagent(subagent_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("子代理不存在: {subagent_id}"))?;
    if terminal_status(&row.status) {
        return Ok(result_from_row(&row));
    }
    match rx {
        Some(mut rx) => {
            if let Some(result) = rx.borrow().clone() {
                return Ok(result);
            }
            loop {
                rx.changed()
                    .await
                    .map_err(|_| "子代理等待通道已关闭".to_string())?;
                if let Some(result) = rx.borrow().clone() {
                    return Ok(result);
                }
            }
        }
        None => {
            // 回退轮询（非常规路径）
            for _ in 0..600 {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let Some(row) = state
                    .store
                    .get_subagent(subagent_id)
                    .await
                    .map_err(|error| error.to_string())?
                else {
                    return Err(format!("子代理不存在: {subagent_id}"));
                };
                if terminal_status(&row.status) {
                    return Ok(result_from_row(&row));
                }
            }
            Err("等待子代理超时".to_string())
        }
    }
}

#[async_trait]
impl SubagentHandler for ServerSubagentHandler {
    async fn spawn(&self, request: SubagentSpawnRequest) -> Result<SubagentResult, String> {
        let row = spawn_subagent(
            &self.state,
            SpawnSubagentArgs {
                root_session_id: self.root_session_id.clone(),
                parent_run_id: self.parent_run_id.clone(),
                depth: self.depth + 1,
                task_id: request.task_id,
                node_key: request.node_key,
                title: request.title,
                instruction: request.instruction,
                acceptance: request.acceptance,
                role: request.role,
                max_turns: request.max_turns,
            },
        )
        .await?;
        Ok(result_from_row(&row))
    }

    async fn wait(&self, subagent_id: &str) -> Result<SubagentResult, String> {
        let row = self
            .state
            .store
            .get_subagent(subagent_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("子代理不存在: {subagent_id}"))?;
        if row.root_session_id != self.root_session_id {
            return Err("子代理不属于当前会话".to_string());
        }
        wait_for_subagent(&self.state, subagent_id).await
    }

    async fn call(&self, tool: &str, args_json: &str) -> Result<String, String> {
        let args = parse_args(args_json);
        match tool {
            SPAWN_SUBAGENT_TOOL => {
                let title = args
                    .get("title")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let instruction = args
                    .get("instruction")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if title.is_empty() || instruction.is_empty() {
                    return Err("title 与 instruction 必填".to_string());
                }
                let row = spawn_subagent(
                    &self.state,
                    SpawnSubagentArgs {
                        root_session_id: self.root_session_id.clone(),
                        parent_run_id: self.parent_run_id.clone(),
                        depth: self.depth + 1,
                        task_id: args
                            .get("task_id")
                            .and_then(|value| value.as_str())
                            .map(str::to_string),
                        node_key: None,
                        title,
                        instruction,
                        acceptance: args
                            .get("acceptance")
                            .and_then(|value| value.as_str())
                            .map(str::to_string),
                        role: args
                            .get("role")
                            .and_then(|value| value.as_str())
                            .map(str::to_string),
                        max_turns: args
                            .get("max_turns")
                            .and_then(|value| value.as_u64())
                            .map(|value| value as u32),
                    },
                )
                .await?;
                Ok(serde_json::to_string_pretty(&json!({
                    "subagent_id": row.id,
                    "child_session_id": row.child_session_id,
                    "task_id": row.task_id,
                    "status": row.status,
                    "note": "子代理已创建并在后台执行；可用 list_subagents / get_subagent_result 查看结果，用 search_subagent_traces 检索过程。"
                }))
                .unwrap_or_default())
            }
            LIST_SUBAGENTS_TOOL => {
                let filter = args
                    .get("status")
                    .and_then(|value| value.as_str())
                    .map(str::trim);
                let rows = self
                    .state
                    .store
                    .list_subagents(&self.root_session_id)
                    .await
                    .map_err(|error| error.to_string())?;
                let items: Vec<Value> = rows
                    .into_iter()
                    .filter(|row| filter.is_none_or(|status| row.status == status))
                    .map(|row| {
                        json!({
                            "subagent_id": row.id,
                            "name": row.name,
                            "role": row.role,
                            "status": row.status,
                            "task_id": row.task_id,
                            "child_session_id": row.child_session_id,
                            "result_summary": row.result_summary.map(|text| summarize_text(&text, 400)),
                            "error": row.error,
                            "created_at": row.created_at,
                            "started_at": row.started_at,
                            "ended_at": row.ended_at,
                        })
                    })
                    .collect();
                serde_json::to_string_pretty(&json!({ "subagents": items }))
                    .map_err(|error| error.to_string())
            }
            GET_SUBAGENT_RESULT_TOOL => {
                let id = args
                    .get("subagent_id")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .trim();
                if id.is_empty() {
                    return Err("subagent_id 必填".to_string());
                }
                let row = self
                    .state
                    .store
                    .get_subagent(id)
                    .await
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| format!("子代理不存在: {id}"))?;
                if row.root_session_id != self.root_session_id {
                    return Err("子代理不属于当前会话".to_string());
                }
                let trace = self
                    .state
                    .store
                    .subagent_trace(&row.child_session_id, 12)
                    .await
                    .unwrap_or_default();
                let findings: Vec<Value> = self
                    .state
                    .store
                    .list_board_findings(&self.root_session_id)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|finding| row.task_id.is_some() && finding.task_id == row.task_id)
                    .map(|finding| {
                        json!({
                            "kind": finding.kind,
                            "content": finding.content,
                            "source": finding.source,
                            "created_at": finding.created_at,
                        })
                    })
                    .collect();
                serde_json::to_string_pretty(&json!({
                    "subagent": {
                        "subagent_id": row.id,
                        "name": row.name,
                        "role": row.role,
                        "status": row.status,
                        "task_id": row.task_id,
                        "result_summary": row.result_summary,
                        "error": row.error,
                    },
                    "findings": findings,
                    "trace": trace,
                }))
                .map_err(|error| error.to_string())
            }
            STEER_SUBAGENT_TOOL => {
                let id = args
                    .get("subagent_id")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .trim();
                let message = args
                    .get("message")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .trim();
                if id.is_empty() || message.is_empty() {
                    return Err("subagent_id 与 message 必填".to_string());
                }
                let row = self
                    .state
                    .store
                    .get_subagent(id)
                    .await
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| format!("子代理不存在: {id}"))?;
                if row.root_session_id != self.root_session_id {
                    return Err("子代理不属于当前会话".to_string());
                }
                if terminal_status(&row.status) {
                    return Err(format!("子代理已结束（{}），无法纠偏", row.status));
                }
                let child = self
                    .state
                    .store
                    .get_session(&row.child_session_id)
                    .await
                    .map_err(|error| error.to_string())?;
                let Some(run_id) = child.and_then(|session| session.active_run_id) else {
                    return Err("子代理尚未开始运行（queued），请稍后再试".to_string());
                };
                self.state
                    .store
                    .enqueue_input(
                        &row.child_session_id,
                        Some(&run_id),
                        "steer",
                        &wc_agent::MessageContent::text(message).to_json(),
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(format!("已向子代理 {id} 发送纠偏指令（下一轮生效）"))
            }
            CANCEL_SUBAGENT_TOOL => {
                let id = args
                    .get("subagent_id")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .trim();
                if id.is_empty() {
                    return Err("subagent_id 必填".to_string());
                }
                let text =
                    cancel_subagent_by_id(&self.state, id, Some(&self.root_session_id)).await?;
                Ok(text)
            }
            SEARCH_SUBAGENT_TRACES_TOOL => {
                let query = args
                    .get("query")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .trim();
                if query.is_empty() {
                    return Err("query 必填".to_string());
                }
                let limit = args
                    .get("limit")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(10) as usize;
                let exclude = if self.depth > 0 {
                    Some(self.caller_child_session_id.as_str())
                } else {
                    None
                };
                let rows = self
                    .state
                    .store
                    .search_subagent_traces(&self.root_session_id, exclude, query, limit)
                    .await
                    .map_err(|error| error.to_string())?;
                serde_json::to_string_pretty(&json!({ "matches": rows }))
                    .map_err(|error| error.to_string())
            }
            GET_SUBAGENT_TRACE_TOOL => {
                let id = args
                    .get("subagent_id")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .trim();
                if id.is_empty() {
                    return Err("subagent_id 必填".to_string());
                }
                let row = self
                    .state
                    .store
                    .get_subagent(id)
                    .await
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| format!("子代理不存在: {id}"))?;
                if row.root_session_id != self.root_session_id {
                    return Err("子代理不属于当前会话".to_string());
                }
                let limit = args
                    .get("limit")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(12) as usize;
                let trace = self
                    .state
                    .store
                    .subagent_trace(&row.child_session_id, limit)
                    .await
                    .map_err(|error| error.to_string())?;
                serde_json::to_string_pretty(&json!({
                    "subagent_id": row.id,
                    "name": row.name,
                    "status": row.status,
                    "trace": trace,
                }))
                .map_err(|error| error.to_string())
            }
            _ => Err(format!("未知子代理工具: {tool}")),
        }
    }
}

/// 取消子代理（供工具与 API 共用）。
pub(crate) async fn cancel_subagent_by_id(
    state: &Arc<AppState>,
    id: &str,
    expect_root: Option<&str>,
) -> Result<String, String> {
    let row = state
        .store
        .get_subagent(id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("子代理不存在: {id}"))?;
    if let Some(root) = expect_root
        && row.root_session_id != root
    {
        return Err("子代理不属于当前会话".to_string());
    }
    if terminal_status(&row.status) {
        return Ok(format!("子代理 {id} 已结束（{}）", row.status));
    }
    let cancelled = state.runs.cancel(&row.child_session_id);
    if cancelled {
        return Ok(format!(
            "已请求取消子代理 {id}（运行中，稍后变为 cancelled）"
        ));
    }
    // 还在排队（queued）：直接标记取消并唤醒等待者
    let ended_now = wc_core::clock::now_rfc3339();
    let _ = state
        .store
        .update_subagent(
            id,
            SubagentPatch {
                status: Some("cancelled".to_string()),
                error: Some("已取消（排队中）".to_string()),
                ended_at: Some(ended_now),
                ..Default::default()
            },
        )
        .await;
    if let Some(task_id) = &row.task_id {
        let _ = state
            .store
            .update_board_task(
                task_id,
                BoardTaskPatch {
                    status: Some("failed".to_string()),
                    review_note: Some("子代理在排队阶段被取消".to_string()),
                    ..Default::default()
                },
            )
            .await;
    }
    publish_event(
        state,
        &row.root_session_id,
        row.parent_run_id.as_deref(),
        "subagent.finished",
        json!({
            "subagent_id": id,
            "child_session_id": row.child_session_id,
            "task_id": row.task_id,
            "status": "cancelled",
            "error": "已取消（排队中）",
        }),
    );
    state.subagents.resolve(
        id,
        SubagentResult {
            id: id.to_string(),
            status: "cancelled".to_string(),
            result_summary: None,
            error: Some("已取消（排队中）".to_string()),
            task_id: row.task_id.clone(),
        },
    );
    Ok(format!("已取消排队中的子代理 {id}"))
}

// ---------------------------------------------------------------- HTTP API

fn validation(problems: Vec<wc_core::profile::FieldProblem>) -> HttpError {
    crate::api::validation(problems)
}

fn api_error(code: wc_core::ErrorCode, message: impl Into<String>) -> HttpError {
    HttpError::new(code, message)
}

/// `POST /api/sessions/{id}/subagents`：人工派生子代理（人在环路）。
#[derive(Debug, Deserialize)]
pub struct CreateSubagentBody {
    pub title: String,
    pub instruction: String,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub acceptance: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub max_turns: Option<u32>,
}

pub async fn create_subagent(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<CreateSubagentBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let session = crate::api::resolve_session(&state, &session_id).await?;
    let root_session_id = session
        .parent_session_id
        .unwrap_or_else(|| session.id.clone());
    let title = body.title.trim().to_string();
    if title.is_empty() {
        return Err(validation(vec![wc_core::profile::FieldProblem::new(
            "title",
            "子代理标题不能为空",
        )]));
    }
    if body.instruction.trim().is_empty() {
        return Err(validation(vec![wc_core::profile::FieldProblem::new(
            "instruction",
            "子代理指令不能为空",
        )]));
    }
    let row = spawn_subagent(
        &state,
        SpawnSubagentArgs {
            root_session_id,
            parent_run_id: None,
            depth: 1,
            task_id: body.task_id,
            node_key: None,
            title,
            instruction: body.instruction,
            acceptance: body.acceptance,
            role: body.role,
            max_turns: body.max_turns,
        },
    )
    .await
    .map_err(|message| {
        validation(vec![wc_core::profile::FieldProblem::new(
            "subagent", message,
        )])
    })?;
    Ok((StatusCode::CREATED, Json(json!({ "subagent": row }))))
}

/// `GET /api/subagents/{id}`：子代理详情（元数据 + 关联 findings + 子会话最近消息）。
pub async fn get_subagent(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let row = state
        .store
        .get_subagent(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| api_error(wc_core::ErrorCode::NotFound, format!("子代理不存在: {id}")))?;
    let findings = state
        .store
        .list_board_findings(&row.root_session_id)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|finding| row.task_id.is_some() && finding.task_id == row.task_id)
        .collect::<Vec<_>>();
    let messages = state
        .store
        .history(&row.child_session_id, 60)
        .await
        .unwrap_or_default();
    Ok(Json(json!({
        "subagent": row,
        "findings": findings,
        "messages": messages,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SteerSubagentBody {
    pub message: String,
}

/// `POST /api/subagents/{id}/steer`：向运行中的子代理发送纠偏消息。
pub async fn steer_subagent(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<SteerSubagentBody>,
) -> Result<Json<Value>, HttpError> {
    let message = body.message.trim();
    if message.is_empty() {
        return Err(validation(vec![wc_core::profile::FieldProblem::new(
            "message",
            "纠偏内容不能为空",
        )]));
    }
    let row = state
        .store
        .get_subagent(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| api_error(wc_core::ErrorCode::NotFound, format!("子代理不存在: {id}")))?;
    if terminal_status(&row.status) {
        return Err(api_error(
            wc_core::ErrorCode::Conflict,
            format!("子代理已结束（{}），无法纠偏", row.status),
        ));
    }
    let child = state
        .store
        .get_session(&row.child_session_id)
        .await
        .map_err(HttpError::from)?;
    let Some(run_id) = child.and_then(|session| session.active_run_id) else {
        return Err(api_error(
            wc_core::ErrorCode::Conflict,
            "子代理尚未开始运行（queued），请稍后再试",
        ));
    };
    state
        .store
        .enqueue_input(
            &row.child_session_id,
            Some(&run_id),
            "steer",
            &wc_agent::MessageContent::text(message).to_json(),
        )
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({ "queued": true, "subagent_id": id })))
}

/// `POST /api/subagents/{id}/cancel`：取消子代理。
pub async fn cancel_subagent(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let text = cancel_subagent_by_id(&state, &id, None)
        .await
        .map_err(|message| {
            validation(vec![wc_core::profile::FieldProblem::new(
                "subagent", message,
            )])
        })?;
    Ok(Json(json!({ "ok": true, "message": text })))
}

/// `GET /api/sessions/{id}/subagents/traces?q=`：检索该根会话下所有子代理过程。
#[derive(Debug, Deserialize)]
pub struct TraceQuery {
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

pub async fn search_subagent_traces(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(query): Query<TraceQuery>,
) -> Result<Json<Value>, HttpError> {
    let session = crate::api::resolve_session(&state, &session_id).await?;
    let root_session_id = session.parent_session_id.unwrap_or(session.id);
    let q = query.q.unwrap_or_default();
    let matches = if q.trim().is_empty() {
        Vec::new()
    } else {
        state
            .store
            .search_subagent_traces(&root_session_id, None, q.trim(), query.limit.unwrap_or(20))
            .await
            .map_err(HttpError::from)?
    };
    Ok(Json(json!({ "matches": matches })))
}
