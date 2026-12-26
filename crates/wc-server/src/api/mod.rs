//! REST 接口：会话 / 消息 / 运行控制 / 通道查询 / 模型 Profile（M1）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use wc_agent::context::{CompactionConfig, ManagerKind};
use wc_agent::{DigestConfig, MessageContent, RunSpec};
use wc_channel::ChannelStore;
use wc_core::profile::{FieldProblem, ProfileInput};
use wc_core::roles::{Role, RoleBinding, validate_bindings};
use wc_core::settings;
use wc_core::{ApiError, Channel, ChannelFilter, ErrorCode};
use wc_llm::{ModelRuntime, Provider, build_provider, test_connectivity};
use wc_store::SessionRow;
use wc_tools::{RiskLevel, ToolRegistry};

use crate::agent_store::SqliteAgentStore;
use crate::auth::AuthUser;
use crate::error::HttpError;
use crate::state::AppState;

// ---------------------------------------------------------------- 请求体

/// `POST /api/sessions`
#[derive(Debug, Deserialize)]
pub struct CreateSessionBody {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// 绑定已登记的工作空间（优先于 cwd；cwd 将被设为工作空间根目录）。
    #[serde(default)]
    pub workspace_id: Option<i64>,
    /// 初始绑定的资产组（授权该会话使用组内资产；可留空，之后在会话界面绑定）。
    #[serde(default)]
    pub asset_group_ids: Option<Vec<String>>,
}

/// `PATCH /api/sessions/{id}`
///
/// `title`：改标题；`cwd`：改工作目录（字符串 / 空串清空 / 缺省不改；`null` 也当清空）。
#[derive(Debug, Deserialize)]
pub struct RenameSessionBody {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

/// `POST /api/sessions/{id}/messages`
#[derive(Debug, Deserialize)]
pub struct PostMessageBody {
    pub content: String,
    #[serde(default)]
    pub client_msg_id: Option<String>,
    /// 已上传的附件 id（§5.7）：图片替为占位文本，文本类嵌入正文。
    #[serde(default)]
    pub attachments: Vec<String>,
}

/// `POST /api/sessions/{id}/steer` 与 `/followup`
#[derive(Debug, Deserialize)]
pub struct QueueInputBody {
    pub content: String,
}

/// `POST /api/sessions/{id}/resume`
#[derive(Debug, Deserialize)]
pub struct ResumeBody {
    #[serde(default)]
    pub goal: Option<String>,
}

// ---------------------------------------------------------------- 工具函数

pub(crate) fn validation(problems: Vec<FieldProblem>) -> HttpError {
    let first = problems
        .first()
        .cloned()
        .unwrap_or_else(|| FieldProblem::new("", "参数不合法"));
    HttpError(
        ApiError::new(ErrorCode::Validation, first.message)
            .with_field(first.field)
            .with_details(json!({ "problems": problems })),
    )
}

fn session_not_found(session_id: &str) -> HttpError {
    HttpError(ApiError::new(
        ErrorCode::NotFound,
        format!("会话不存在: {session_id}"),
    ))
}

/// 取会话或 404（多个模块复用）。
pub(crate) async fn resolve_session(
    state: &Arc<AppState>,
    session_id: &str,
) -> Result<SessionRow, HttpError> {
    state
        .store
        .get_session(session_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| session_not_found(session_id))
}

fn session_view(state: &AppState, session: SessionRow) -> Value {
    let running = state.runs.is_running(&session.id) || session.active_run_id.is_some();
    let has_project_config = session
        .cwd
        .as_deref()
        .map(|cwd| crate::trust::has_project_config(std::path::Path::new(cwd)))
        .unwrap_or(false);
    // `cwd_trusted` 动态算（DB 列只在旧版本 approve 时写入，会与 trust.json 脱节）。
    let cwd_trusted = session
        .cwd
        .as_deref()
        .map(|cwd| {
            let dir = std::path::Path::new(cwd);
            crate::trust::has_project_config(dir)
                && crate::trust::is_project_trusted(&state.paths, dir)
        })
        .unwrap_or(false);
    let mut value = serde_json::to_value(&session).unwrap_or_else(|_| json!({}));
    value["running"] = json!(running);
    value["has_project_config"] = json!(has_project_config);
    value["cwd_trusted"] = json!(cwd_trusted);
    value
}

fn workdir_for(session: &SessionRow) -> Result<PathBuf, HttpError> {
    if let Some(cwd) = session
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
    {
        let path = PathBuf::from(cwd);
        if path.is_dir() {
            return Ok(path);
        }
        return Err(HttpError(ApiError::new(
            ErrorCode::Validation,
            format!("会话工作目录不存在: {cwd}"),
        )));
    }
    std::env::current_dir().map_err(|error| {
        HttpError(ApiError::new(
            ErrorCode::Internal,
            format!("无法确定当前工作目录: {error}"),
        ))
    })
}

/// 设置快照（key → value）。
type SettingsMap = std::collections::HashMap<String, serde_json::Value>;

pub(crate) async fn settings_map(state: &Arc<AppState>) -> Result<SettingsMap, HttpError> {
    let snapshot = state
        .store
        .settings_snapshot()
        .await
        .map_err(HttpError::from)?;
    Ok(snapshot
        .into_iter()
        .map(|(key, value, _)| (key, value))
        .collect())
}

/// 组装多角色运行时（profile + 密钥 + 绑定 + 激活项）。
///
/// `session_id` 给出时应用会话级角色覆盖（`PUT /api/sessions/{id}/roles`）。
pub(crate) async fn load_runtime(
    state: &Arc<AppState>,
    session_id: Option<&str>,
) -> Result<Arc<ModelRuntime>, HttpError> {
    let profiles = state.store.list_profiles().await.map_err(HttpError::from)?;
    if profiles.is_empty() {
        return Err(HttpError(ApiError::new(
            ErrorCode::RoleProfileMissing,
            "还没有可用的模型 Profile：请先在设置页添加并激活一个模型",
        )));
    }

    let mut keys = std::collections::HashMap::new();
    for profile in &profiles {
        let key = state
            .store
            .api_key_for(profile.id, &state.secrets)
            .await
            .map_err(HttpError::from)?;
        keys.insert(profile.id, key);
    }
    let mut bindings = state
        .store
        .list_role_bindings()
        .await
        .map_err(HttpError::from)?;
    // M7：会话级角色覆盖（难会话升级/灰度对比；只影响这个会话）。
    if let Some(session_id) = session_id {
        let overrides = state
            .store
            .list_session_roles(session_id)
            .await
            .map_err(HttpError::from)?;
        for (role_text, profile_name) in overrides {
            let Some(role) = Role::parse(&role_text) else {
                continue;
            };
            let Some(profile) = profiles.iter().find(|item| item.name == profile_name) else {
                return Err(HttpError(ApiError::new(
                    ErrorCode::Validation,
                    format!("会话级角色覆盖的 profile 不存在: {profile_name}"),
                )));
            };
            if !profile.enabled {
                return Err(HttpError(ApiError::new(
                    ErrorCode::ProfileDisabled,
                    format!("会话级角色覆盖的 profile 已停用: {profile_name}"),
                )));
            }
            if let Some(binding) = bindings.iter_mut().find(|binding| binding.role == role) {
                binding.profile = profile_name;
            } else {
                bindings.push(wc_core::roles::RoleBinding {
                    role,
                    profile: profile_name,
                    temperature: None,
                    max_output: None,
                    thinking: None,
                    fallbacks: Vec::new(),
                });
            }
        }
    }
    let mut active = state
        .store
        .active_profile_name()
        .await
        .map_err(HttpError::from)?
        .filter(|name| !name.trim().is_empty());
    // 单模型兼容：只配了一个 profile 且未激活时自动用它（M1 的行为）。
    if active.is_none() && profiles.len() == 1 {
        active = Some(profiles[0].name.clone());
    }

    let mut runtime = ModelRuntime::from_profiles(profiles, &keys, bindings, active)
        .map_err(|error| HttpError(ApiError::new(error.code(), error.summary())))?;
    crate::llm_records::attach_to_runtime(state, &mut runtime, session_id).await;
    Ok(Arc::new(runtime))
}

/// 会话级审批门：同一会话复用同一个门（会话级授权存在门里，删会话时丢弃）；
/// 但审批/范围/turbo 等安全配置变化时指纹变化，会重建门（旧会话授权随之失效，更安全）。
pub(crate) fn gate_for(
    state: &Arc<AppState>,
    session_id: &str,
    settings: &SettingsMap,
    session_target_scope: Option<&str>,
) -> Arc<wc_tools::Gate> {
    let mut guard = state
        .gates
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let ceiling = settings
        .get("tools.allow_risk")
        .and_then(|value| value.as_str())
        .and_then(RiskLevel::parse)
        .unwrap_or(RiskLevel::Medium);
    let approval_rules = parse_rule_entries(
        settings.get("tools.approval_rules"),
        "invalid-approval-rules-config",
    );
    let mut deny_rules = parse_rule_entries(
        settings.get("tools.deny_rules"),
        "invalid-deny-rules-config",
    );
    let tool_policies = match wc_tools::parse_tool_policies_strict(
        settings
            .get("tools.policies")
            .and_then(|value| value.as_str())
            .unwrap_or("{}"),
    ) {
        Ok(policies) => policies,
        Err(error) => {
            tracing::error!(%error, "工具策略配置无效：按 fail-closed 处理");
            deny_rules.push(wc_tools::fail_closed_rule(
                "invalid-tool-policies",
                format!("工具策略配置无效（{error}）"),
            ));
            Default::default()
        }
    };
    let timeout_seconds = settings::int_or(
        settings.get("tools.approval_timeout_seconds"),
        "tools.approval_timeout_seconds",
    )
    .max(1) as u64;
    let timeout = std::time::Duration::from_secs(timeout_seconds);
    let turbo = settings::bool_or(settings.get("tools.turbo"), "tools.turbo");
    let target_scope_text = session_target_scope
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            settings
                .get("tools.target_scope")
                .and_then(|value| value.as_str())
                .unwrap_or("[]")
                .to_string()
        });
    let target_scope = match wc_tools::TargetScope::parse_json(&target_scope_text) {
        Ok(scope) => scope,
        Err(error) => {
            tracing::error!(%error, "目标范围配置无效：按 fail-closed 处理");
            deny_rules.push(wc_tools::fail_closed_rule(
                "invalid-target-scope",
                format!("目标范围配置无效（{error}）"),
            ));
            wc_tools::TargetScope::empty()
        }
    };
    let target_scope_mode = settings
        .get("tools.target_scope_mode")
        .and_then(|value| value.as_str())
        .and_then(wc_tools::TargetScopeMode::parse)
        .unwrap_or(wc_tools::TargetScopeMode::Approval);
    let fingerprint = format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}",
        ceiling.as_str(),
        settings
            .get("tools.approval_rules")
            .and_then(|value| value.as_str())
            .unwrap_or(""),
        settings
            .get("tools.deny_rules")
            .and_then(|value| value.as_str())
            .unwrap_or(""),
        settings
            .get("tools.policies")
            .and_then(|value| value.as_str())
            .unwrap_or("{}"),
        timeout_seconds,
        turbo,
        target_scope_mode.as_str(),
        target_scope_text,
        session_target_scope.unwrap_or(""),
    );
    if let Some((existing_fingerprint, gate)) = guard.get(session_id)
        && existing_fingerprint == &fingerprint
    {
        return gate.clone();
    }
    let gate = Arc::new(wc_tools::Gate::new(wc_tools::GateConfig {
        allow_risk: ceiling,
        deny_rules,
        approval_rules,
        approval_timeout: timeout,
        tool_policies,
        target_scope,
        target_scope_mode,
        turbo,
    }));
    guard.insert(session_id.to_string(), (fingerprint, gate.clone()));
    gate
}

/// 解析规则 JSON；解析/校验失败时 **fail-closed**（用全命中规则兑底，不静默放行）。
fn parse_rule_entries(value: Option<&Value>, fallback_id: &str) -> Vec<wc_tools::RuleEntry> {
    let Some(text) = value.and_then(|value| value.as_str()) else {
        return Vec::new();
    };
    match wc_tools::parse_rules_strict(text) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::error!(%error, rule_list = fallback_id, "审批规则配置无效：按 fail-closed 处理");
            vec![wc_tools::fail_closed_rule(
                fallback_id,
                format!("规则配置无效（{error}）：请修正设置"),
            )]
        }
    }
}

/// 解析 `tools.disabled`（JSON 字符串数组；坏值按空数组处理）。
fn parse_disabled_tools(text: &str) -> Vec<String> {
    parse_disabled_tools_strict(text).unwrap_or_default()
}

/// 严格解析 `tools.disabled`（设置写入校验用）。
fn parse_disabled_tools_strict(text: &str) -> Result<Vec<String>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let list: Vec<String> = serde_json::from_str(text)
        .map_err(|error| format!("tools.disabled 必须是 JSON 字符串数组: {error}"))?;
    for name in &list {
        if name.trim().is_empty() {
            return Err("tools.disabled 里不能有空工具名".to_string());
        }
    }
    Ok(list)
}

/// 删除会话时一并丢掉该会话的审批门（会话级授权随之失效）。
fn drop_gate(state: &Arc<AppState>, session_id: &str) {
    if let Ok(mut guard) = state.gates.lock() {
        guard.remove(session_id);
    }
}

/// 取 executor 链头的 Provider；区分「没有 profile」与「激活的 profile 被停用」。
async fn executor_provider_for(
    state: &Arc<AppState>,
    runtime: &Arc<ModelRuntime>,
) -> Result<Arc<dyn Provider>, HttpError> {
    if let Some(provider) = runtime.executor_provider() {
        return Ok(provider);
    }
    if let Some(name) = state
        .store
        .active_profile_name()
        .await
        .map_err(HttpError::from)?
        .filter(|name| !name.trim().is_empty())
        && let Some(profile) = state
            .store
            .get_profile_by_name(&name)
            .await
            .map_err(HttpError::from)?
        && !profile.enabled
    {
        return Err(HttpError(ApiError::new(
            ErrorCode::ProfileDisabled,
            format!("模型 Profile「{}」已停用", profile.name),
        )));
    }
    Err(HttpError(ApiError::new(
        ErrorCode::RoleProfileMissing,
        "还没有可用的模型 Profile：请先在设置页添加并激活一个模型",
    )))
}

/// 启动一次运行（登记 + 后台任务）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn spawn_run(
    state: &Arc<AppState>,
    session_id: &str,
    run_id: &str,
    workdir: PathBuf,
    provider: Arc<dyn Provider>,
    runtime: Arc<ModelRuntime>,
    settings: SettingsMap,
    resume_plan_id: Option<String>,
    prior_spent_tokens: u64,
    session_target_scope: Option<String>,
    mut subagent_ctx: Option<crate::subagents::SubagentRunContext>,
) {
    let session_owned = session_id.to_string();
    let run_owned = run_id.to_string();
    let subagent_id = subagent_ctx.as_ref().map(|ctx| ctx.subagent_id.clone());
    let subagent_root = subagent_ctx
        .as_ref()
        .map(|ctx| ctx.root_session_id.clone())
        .unwrap_or_else(|| session_owned.clone());
    let subagent_depth = subagent_ctx.as_ref().map(|ctx| ctx.depth).unwrap_or(0);
    let subagent_max_turns = subagent_ctx.as_ref().and_then(|ctx| ctx.max_turns);
    let subagent_max_tokens = subagent_ctx.as_ref().and_then(|ctx| ctx.max_tokens);
    let subagent_timeout_secs = subagent_ctx.as_ref().and_then(|ctx| ctx.timeout_seconds);
    let mut subagent_completion = subagent_ctx.as_mut().and_then(|ctx| ctx.completion.take());
    let is_subagent = subagent_id.is_some();
    // 子代理产物与父会话共享根会话产物目录（sessions/<root_session_id>/），父级验收才能看到。
    let output_session_id = if is_subagent {
        subagent_root.clone()
    } else {
        session_owned.clone()
    };
    let notify_subagent_id = subagent_id.clone();
    let notify_subagent_root = subagent_root.clone();
    runtime.set_run_context(Some(&run_owned), subagent_id.as_deref());
    let provider: Arc<dyn Provider> = match runtime.recorder() {
        Some(recorder) => {
            let profile = runtime
                .executor_profile()
                .map(|profile| profile.name.clone())
                .unwrap_or_default();
            let model = runtime
                .executor_profile()
                .map(|profile| profile.model.clone())
                .unwrap_or_else(|| provider.model().to_string());
            wc_llm::recording_provider(
                provider,
                recorder,
                wc_core::roles::Role::Executor,
                &profile,
                &model,
            )
        }
        None => provider,
    };
    let token = CancellationToken::new();
    if !state.runs.register(session_id, &run_owned, token.clone()) {
        tracing::warn!(session = %session_id, "该会话已有活动运行，无法登记新运行");
        if let Some(tx) = subagent_completion.take() {
            let _ = tx.send(crate::subagents::RunCompletion {
                status: "failed".to_string(),
                error: Some("该会话已有活动运行".to_string()),
                turns: 0,
                tokens: 0,
            });
        }
        let state_clone = state.clone();
        let session_for_task = session_owned.clone();
        let run_for_fail = run_owned.clone();
        tokio::spawn(async move {
            let _ = state_clone
                .store
                .set_run_status(&run_for_fail, "failed", Some("会话已有活动运行"))
                .await;
            let _ = state_clone.writer.flush().await;
            // register 失败不得清理仍活跃的旧 run 的令牌（按失败 run_id 匹配，不会误删）
            state_clone.runs.finish(&session_for_task, &run_for_fail);
        });
        return;
    }

    let ceiling = settings
        .get("tools.allow_risk")
        .and_then(|value| value.as_str())
        .and_then(RiskLevel::parse)
        .unwrap_or(RiskLevel::Medium);
    let mut registry = ToolRegistry::builtin_with_ceiling(ceiling);
    // M6：CLI-tool（cli-tools.json；项目级走信任门）+ 风险档照常过上限/审批
    for cli_tool in
        crate::cli_tools::load_active(&state.paths, workdir.is_dir().then_some(workdir.as_path()))
    {
        registry.register_deferred(Arc::new(cli_tool));
    }
    // 自定义工具：HTTP / 脚本（custom-tools.json；项目级走信任门）+ 风险档照常过上限/审批
    for custom_tool in crate::custom_tools::load_active(
        &state.paths,
        workdir.is_dir().then_some(workdir.as_path()),
    ) {
        registry.register_deferred(custom_tool);
    }
    let tools = Arc::new(registry);
    let agent_store = Arc::new(SqliteAgentStore::new(
        state.store.clone(),
        state.paths.evidence_dir.clone(),
    ));
    let workdir_cwd = workdir.is_dir().then(|| workdir.clone());
    let mut spec = RunSpec::new(
        session_owned.clone(),
        run_owned.clone(),
        workdir,
        tools,
        provider,
        agent_store,
        state.writer.clone(),
        state.deltas.clone(),
        token,
    );
    let effective_scope_text = session_target_scope
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            settings
                .get("tools.target_scope")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("[]")
                .to_string()
        });
    let gate = gate_for(
        state,
        session_id,
        &settings,
        session_target_scope.as_deref(),
    );
    // 数据类工具统一挂根会话（0.3.3）：子代理的资产 / 事实 / 发现 / 流量必须写进根会话探索图，
    // 否则 planner、覆盖度与父执行器看不到子代理情报（子会话只承载自己的消息与运行记录）。
    spec.env = Some(Arc::new(crate::tool_env::ServerToolEnv::new(
        state.clone(),
        subagent_root.clone(),
        settings.clone(),
        effective_scope_text,
        gate.target_scope_handle(),
        state.rate_limiter.clone(),
    )));
    spec.roles = Some(runtime.clone());
    spec.compaction = CompactionConfig::from_lookup(|key| settings.get(key).cloned());
    spec.digest = DigestConfig::from_lookup(|key| settings.get(key).cloned());
    spec.context_window = runtime
        .executor_profile()
        .and_then(|profile| profile.context_window)
        .map(|window| window as usize)
        .unwrap_or(wc_llm::catalog::default_context_window() as usize);
    spec.inline_output_bytes = wc_core::settings::int_or(
        settings.get("tools.inline_output_bytes"),
        "tools.inline_output_bytes",
    )
    .max(0) as usize;
    spec.run_timeout = {
        let minutes = wc_core::settings::int_or(
            settings.get("limits.run_timeout_minutes"),
            "limits.run_timeout_minutes",
        );
        (minutes > 0).then(|| std::time::Duration::from_secs(minutes as u64 * 60))
    };
    spec.tool_timeout = std::time::Duration::from_secs(
        wc_core::settings::int_or(
            settings.get("limits.tool_timeout_seconds"),
            "limits.tool_timeout_seconds",
        )
        .max(1) as u64,
    );
    // 开关打开 + planner 角色可用（显式绑定优先，未绑定则用当前激活模型兜底）就生成计划。
    spec.enable_planning =
        wc_core::settings::bool_or(settings.get("planning.enabled"), "planning.enabled")
            && runtime.has_role(Role::Planner);
    spec.board_tools = true;
    spec.resume_plan_id = resume_plan_id;
    // ---- M4：审批门、预算、循环检测、输出边界、工具证据 ----
    spec.gate = Some(gate);
    spec.approvals = Some(Arc::new(crate::notify::NotifyingApprovalHandler::new(
        state.approvals.clone(),
        state.clone(),
        runtime.clone(),
        settings.clone(),
        session_id.to_string(),
        run_owned.clone(),
    )) as Arc<dyn wc_tools::ApprovalHandler>);
    spec.budget = wc_agent::Budget::from_lookup(|key| settings.get(key).cloned());
    spec.loop_threshold = wc_core::settings::int_or(
        settings.get("loop.repeat_threshold"),
        "loop.repeat_threshold",
    )
    .max(0) as usize;
    spec.loop_action = wc_agent::LoopAction::parse(&wc_core::settings::str_or(
        settings.get("loop.on_repeat"),
        "loop.on_repeat",
    ))
    .unwrap_or(wc_agent::LoopAction::Notice);
    spec.tool_evidence = true;
    spec.boundary_wrap = true;
    let disabled_tools = parse_disabled_tools(
        settings
            .get("tools.disabled")
            .and_then(|value| value.as_str())
            .unwrap_or("[]"),
    );
    // 内部工具/元工具也受 tools.disabled 约束（不经注册表，需 runner 侧同步检查）
    spec.disabled_tools = disabled_tools.clone();
    // CLI-tool 使用说明（可执行文件路径 / argv 模板 / 参数 schema）注入执行器与规划器上下文：
    // 执行器能直接看到已启用 CLI-tool 的路径与用法，不用猜路径或自己拼命令。
    let (cli_entries, cli_warnings) = crate::cli_tools::list(&state.paths, workdir_cwd.as_deref());
    for entry in cli_entries {
        if entry.active && entry.enabled && !disabled_tools.contains(&entry.name) {
            spec.tool_manifest
                .push(wc_agent::prompt::ToolManifestEntry {
                    name: entry.name,
                    description: entry.description.unwrap_or_default(),
                    command: Some(entry.command),
                    args: entry.args,
                    parameters: entry.params,
                    risk: Some(entry.risk),
                    source: Some("cli".to_string()),
                });
        }
    }
    spec.prompt_warnings.extend(cli_warnings);
    let (custom_entries, custom_warnings) =
        crate::custom_tools::list(&state.paths, workdir_cwd.as_deref());
    for entry in custom_entries {
        if entry.active
            && entry.enabled
            && entry.script_missing != Some(true)
            && !disabled_tools.contains(&entry.name)
        {
            let (command, source) = match entry.kind.as_str() {
                "http" => (
                    Some(format!(
                        "{} {}",
                        entry.method.as_deref().unwrap_or("GET"),
                        entry.url.as_deref().unwrap_or("")
                    )),
                    "http",
                ),
                "script" => (
                    Some(format!(
                        "{} {}",
                        entry.runtime.as_deref().unwrap_or(""),
                        entry.file.as_deref().unwrap_or("")
                    )),
                    "script",
                ),
                _ => (None, "custom"),
            };
            spec.tool_manifest
                .push(wc_agent::prompt::ToolManifestEntry {
                    name: entry.name,
                    description: entry.description.unwrap_or_default(),
                    command,
                    args: Vec::new(),
                    parameters: entry.params,
                    risk: Some(entry.risk),
                    source: Some(source.to_string()),
                });
        }
    }
    spec.prompt_warnings.extend(custom_warnings);
    spec.prior_spent_tokens = prior_spent_tokens;
    // ---- M5：记忆存储（召回注入 + 成功结束后用 memory 角色抽取）----
    let memory_enabled =
        wc_core::settings::bool_or(settings.get("memory.enabled"), "memory.enabled");
    let rejected_ttl_days = wc_core::settings::int_or(
        settings.get("memory.rejected_ttl_days"),
        "memory.rejected_ttl_days",
    );
    let mut group_ids = state
        .store
        .list_session_asset_group_ids(&spec.root_session_id)
        .await
        .unwrap_or_default();
    group_ids.sort();
    let scope_key = group_ids.join("|");
    let scope_isolated = wc_core::settings::bool_or(
        settings.get("memory.scope_isolated_recall"),
        "memory.scope_isolated_recall",
    );
    let auto_extract =
        wc_core::settings::bool_or(settings.get("memory.auto_extract"), "memory.auto_extract");
    spec.memory = Some(Arc::new(
        crate::memory::SqliteMemoryStore::new(state.store.clone())
            .with_rejected_ttl_days(rejected_ttl_days)
            .with_scope(scope_key.clone(), scope_isolated),
    ) as Arc<dyn wc_agent::MemoryStore>);
    spec.memory_enabled = memory_enabled;
    spec.memory_extract = memory_enabled && auto_extract;
    spec.memory_scope_key = scope_key;
    spec.memory_scope_isolated = scope_isolated;
    spec.memory_planner_experience_tokens = wc_core::settings::int_or(
        settings.get("memory.planner_experience_tokens"),
        "memory.planner_experience_tokens",
    )
    .clamp(0, 4_000) as usize;
    let recall_setting = wc_core::settings::int_or(
        settings.get("memory.recall_max_tokens"),
        "memory.recall_max_tokens",
    )
    .max(0) as usize;
    // 注入不得超过统一压缩阈值（留出余量：最多占阈值的 1/4）。
    let threshold = spec.compaction.threshold(spec.context_window);
    spec.memory_recall_tokens = recall_setting.min(threshold / 4);
    spec.memory_recall_half_life_days = wc_core::settings::int_or(
        settings.get("memory.recall_half_life_days"),
        "memory.recall_half_life_days",
    )
    .max(0);
    spec.memory_recall_min_score = wc_core::settings::int_or(
        settings.get("memory.recall_min_score"),
        "memory.recall_min_score",
    )
    .max(0);
    // ---- 子代理模式装配 ----
    let subagents_enabled =
        wc_core::settings::bool_or(settings.get("subagents.enabled"), "subagents.enabled");
    let subagents_max_depth = wc_core::settings::int_or(
        settings.get("subagents.max_depth"),
        "subagents.max_depth",
    )
    .max(0) as u32;
    let subagents_auto =
        wc_core::settings::bool_or(settings.get("subagents.auto"), "subagents.auto");
    spec.root_session_id = subagent_root.clone();
    spec.subagent_id = subagent_id.clone();
    spec.subagent_depth = subagent_depth;
    spec.subagent_tools = subagents_enabled;
    spec.spawn_subagent_allowed = subagents_enabled && subagent_depth < subagents_max_depth;
    spec.subagent_handler = if subagents_enabled {
        Some(crate::subagents::build_handler(
            state,
            &subagent_root,
            Some(run_owned.clone()),
            session_owned.clone(),
            subagent_depth,
        ))
    } else {
        None
    };
    if subagent_id.is_some() {
        // 子代理：不自己出计划（只执行分配指令）、不做会话级记忆抽取（父会话统一抽）、额外预算/超时覆盖
        spec.enable_planning = false;
        spec.memory_extract = false;
        spec.auto_subagents = false;
        if let Some(turns) = subagent_max_turns {
            spec.budget.max_turns = turns.max(1);
            spec.budget.reserve_turns = spec
                .budget
                .reserve_turns
                .min(spec.budget.max_turns.saturating_sub(1));
        }
        if let Some(tokens) = subagent_max_tokens
            && tokens > 0
        {
            spec.budget.max_tokens = tokens;
        }
        if let Some(seconds) = subagent_timeout_secs {
            spec.run_timeout = Some(std::time::Duration::from_secs(seconds.max(1)));
        }
    } else {
        spec.auto_subagents = subagents_enabled && subagents_auto && spec.enable_planning;
    }
    // ---- M6：提示资源（skills / prompt-templates，项目级走信任门）----
    let skills_enabled = wc_core::settings::bool_or(
        settings.get("prompts.skills_enabled"),
        "prompts.skills_enabled",
    );
    let templates_enabled = wc_core::settings::bool_or(
        settings.get("prompts.templates_enabled"),
        "prompts.templates_enabled",
    );
    let cwd = workdir_cwd.clone();
    let mut prompt_resources = crate::prompts::list_all(
        &state.paths,
        cwd.as_deref(),
        skills_enabled,
        templates_enabled,
    );
    let resource_states = state.store.list_resource_states().await.unwrap_or_default();
    crate::prompts::apply_enabled_states(&mut prompt_resources, &resource_states);
    spec.prompt_resources = prompt_resources
        .into_iter()
        .filter(|resource| resource.active)
        .map(|resource| wc_agent::PromptResource {
        name: resource.name,
        kind: resource.kind,
        description: resource.description,
        body: resource.body,
        intents: resource.intents,
        stages: resource.stages,
        tool_chain: resource.tool_chain,
    })
    .collect();
    spec.prompt_recall_max_chars = wc_core::settings::int_or(
        settings.get("prompts.recall_max_chars"),
        "prompts.recall_max_chars",
    )
    .clamp(500, 100_000) as usize;
    spec.max_plan_nodes =
        wc_core::settings::int_or(settings.get("planning.max_nodes"), "planning.max_nodes")
            .clamp(2, 20) as usize;
    spec.history_limit = wc_core::settings::int_or(
        settings.get("context.history_messages"),
        "context.history_messages",
    )
    .clamp(20, 200) as usize;
    spec.digest_input_chars = wc_core::settings::int_or(
        settings.get("memory.digest_input_chars"),
        "memory.digest_input_chars",
    )
    .clamp(1_000, 500_000) as usize;
    spec.keep_recent_tool_results = wc_core::settings::int_or(
        settings.get("context.keep_recent_tool_results"),
        "context.keep_recent_tool_results",
    )
    .clamp(0, 50) as usize;
    spec.fold_tool_result_min_chars = wc_core::settings::int_or(
        settings.get("context.fold_tool_result_min_chars"),
        "context.fold_tool_result_min_chars",
    )
    .clamp(0, 100_000) as usize;
    if let Some(cwd) = cwd
        && crate::trust::has_project_config(&cwd)
        && !crate::trust::is_project_trusted(&state.paths, &cwd)
    {
        spec.prompt_warnings.push(format!(
            "项目目录 {} 含未信任的 .wind-chalk 配置：不加载 mcp.json / cli-tools.json / skills / prompt-templates（在 UI 或 PUT /api/trust 信任后生效）",
            cwd.display()
        ));
    }
    spec.questions = Some(Arc::new(crate::notify::NotifyingQuestionHandler::new(
        state.questions.clone(),
        state.clone(),
        session_id.to_string(),
        run_owned.clone(),
    )) as Arc<dyn wc_agent::QuestionHandler>);
    spec.question_timeout = std::time::Duration::from_secs(
        settings::int_or(
            settings.get("limits.question_timeout_seconds"),
            "limits.question_timeout_seconds",
        )
        .max(1) as u64,
    );
    spec.escalation = wc_agent::EscalationConfig {
        enabled: wc_core::settings::bool_or(
            settings.get("escalation.enabled"),
            "escalation.enabled",
        ),
        target: wc_agent::EscalationTarget::parse(&wc_core::settings::str_or(
            settings.get("escalation.target"),
            "escalation.target",
        ))
        .unwrap_or(wc_agent::EscalationTarget::Pause),
        tool_args_failures: wc_core::settings::int_or(
            settings.get("escalation.tool_args_failures"),
            "escalation.tool_args_failures",
        )
        .max(0) as usize,
    };
    let _ = ManagerKind::Execution;

    let completion_sink = subagent_completion.take();
    let state_clone = state.clone();
    let cwd_for_mcp = workdir_cwd.clone();
    tokio::spawn(async move {
        // M6：拉起生效的 MCP server（信任门 + 超时），把 `mcp__<server>__<tool>` 注册进本轮的工具表。
        let (mcp_tools, mcp_warnings) = crate::cli_tools::connect_mcp_servers(
            &state_clone.paths,
            cwd_for_mcp.as_deref(),
            wc_tools::mcp::DEFAULT_CONNECT_TIMEOUT,
        )
        .await;
        if !mcp_tools.is_empty() {
            let mut registry = (*spec.tools).clone();
            for tool in mcp_tools {
                let tool_spec = tool.spec();
                spec.tool_manifest
                    .push(wc_agent::prompt::ToolManifestEntry {
                        name: tool_spec.name,
                        description: tool_spec.description,
                        command: None,
                        args: Vec::new(),
                        parameters: Some(tool_spec.parameters),
                        risk: Some(tool.risk().as_str().to_string()),
                        source: Some("mcp".to_string()),
                    });
                registry.register_deferred(tool);
            }
            spec.tools = Arc::new(registry);
        }
        // `tools.disabled`：被禁用的工具从本轮注册表移除（内置 / CLI-tool / MCP 都适用）。
        if !disabled_tools.is_empty() {
            let mut registry = (*spec.tools).clone();
            for name in &disabled_tools {
                registry.remove(name);
            }
            spec.tools = Arc::new(registry);
        }
        spec.prompt_warnings.extend(mcp_warnings);
        // 会话产物目录：<工作空间>/sessions/<YYYYMMDD-HHMMSS>（按根会话创建时间；子代理共享根会话目录）。
        match crate::workspaces::session_output_dir(&state_clone.store, &output_session_id).await {
            Some(dir) => match crate::workspaces::ensure_output_dirs(&dir) {
                Ok(dir) => spec.output_dir = Some(dir),
                Err(error) => spec.prompt_warnings.push(error),
            },
            None => spec
                .prompt_warnings
                .push("无法解析会话产物目录（工作空间/工作目录不可用）".to_string()),
        }
        tracing::info!(
            session = %session_owned,
            run = %run_owned,
            "运行开始"
        );
        let outcome = wc_agent::execute(spec).await;
        // 根运行结束后，级联取消其会话树下仍残留的子代理运行。
        crate::api::cancel_descendant_subagents(&state_clone, &session_owned).await;
        // 收尾清理该 run 的内存审批/提问挂起项，避免取消/超时后残留假 pending。
        state_clone
            .approvals
            .cancel_for_session(&session_owned, Some(&run_owned));
        state_clone.questions.cancel_for_session(&session_owned);
        let _ = state_clone
            .store
            .cancel_pending_questions(&session_owned)
            .await;
        if let Some(tx) = completion_sink {
            let _ = tx.send(crate::subagents::RunCompletion {
                status: outcome.status.to_string(),
                error: outcome.error.clone(),
                turns: outcome.turns,
                tokens: outcome.tokens,
            });
        }
        let status_text = outcome.status.to_string();
        if is_subagent {
            crate::notify::dispatch_async(
                &state_clone,
                "subagent.finished",
                json!({
                    "session_id": session_owned,
                    "root_session_id": notify_subagent_root,
                    "run_id": run_owned,
                    "subagent_id": notify_subagent_id,
                    "status": status_text,
                    "turns": outcome.turns,
                    "tokens": outcome.tokens,
                    "error": outcome
                        .error
                        .as_deref()
                        .map(wc_core::redact::scrub_secrets),
                }),
            );
        } else {
            let event = match status_text.as_str() {
                "failed" => "run.failed",
                "cancelled" => "run.cancelled",
                "paused" => "run.paused",
                "budget_exhausted" => "run.budget_exhausted",
                _ => "run.completed",
            };
            crate::notify::dispatch_async(
                &state_clone,
                event,
                json!({
                    "session_id": session_owned,
                    "run_id": run_owned,
                    "status": status_text,
                    "turns": outcome.turns,
                    "tokens": outcome.tokens,
                    "error": outcome
                        .error
                        .as_deref()
                        .map(wc_core::redact::scrub_secrets),
                }),
            );
        }
        tracing::info!(
            session = %session_owned,
            run = %run_owned,
            status = outcome.status,
            turns = outcome.turns,
            tokens = outcome.tokens,
            "运行结束"
        );
        state_clone.runs.finish(&session_owned, &run_owned);
    });
}

// ---------------------------------------------------------------- 鉴权信息

fn profile_store_error(error: wc_store::StoreError) -> HttpError {
    match &error {
        wc_store::StoreError::Invalid(message) if message.contains("同名 profile") => {
            validation(vec![FieldProblem::new("name", message.clone())])
        }
        wc_store::StoreError::SessionNotFound(message) if message.starts_with("profile ") => {
            HttpError(ApiError::new(ErrorCode::NotFound, message.clone()))
        }
        wc_store::StoreError::Conflict(_) => HttpError(error.to_api()),
        _ => HttpError::from(error),
    }
}

// ---------------------------------------------------------------- 审批与项目信任（M4）

/// 区分「字段缺省（`None`）」与「显式 null（`Some(None)`）」的 serde 助手（PATCH 用）。
fn optional_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.is_null() {
        Ok(Some(None))
    } else {
        serde_json::from_value::<T>(value)
            .map(|value| Some(Some(value)))
            .map_err(serde::de::Error::custom)
    }
}

mod admin;
mod approvals;
mod asset_groups;
mod assets;
mod auth;
mod board;
mod content;
mod memory;
mod models;
mod review;
mod sessions;
mod tools;
mod workspaces;

pub use admin::*;
pub use approvals::*;
pub use asset_groups::*;
pub use assets::*;
pub use auth::*;
pub use board::*;
pub use content::*;
pub use memory::*;
pub use models::*;
pub use review::*;
pub use sessions::*;
pub use tools::*;
pub use workspaces::*;
