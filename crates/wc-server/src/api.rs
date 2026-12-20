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
pub(crate) fn spawn_run(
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
    if !state.runs.register(session_id, token.clone()) {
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
        tokio::spawn(async move {
            let _ = state_clone
                .store
                .set_run_status(&run_owned, "failed", Some("会话已有活动运行"))
                .await;
            let _ = state_clone.writer.flush().await;
            state_clone.runs.finish(&session_for_task);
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
        registry.register(Arc::new(cli_tool));
    }
    // 自定义工具：HTTP / 脚本（custom-tools.json；项目级走信任门）+ 风险档照常过上限/审批
    for custom_tool in crate::custom_tools::load_active(
        &state.paths,
        workdir.is_dir().then_some(workdir.as_path()),
    ) {
        registry.register(custom_tool);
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
    spec.judge_send_evidence_body = wc_core::settings::bool_or(
        settings.get("judge.send_evidence_body"),
        "judge.send_evidence_body",
    );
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
    spec.gate = Some(gate_for(
        state,
        session_id,
        &settings,
        session_target_scope.as_deref(),
    ));
    spec.approvals = Some(Arc::new(crate::notify::NotifyingApprovalHandler::new(
        state.approvals.clone(),
        state.clone(),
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
    spec.memory = Some(Arc::new(
        crate::memory::SqliteMemoryStore::new(state.store.clone())
            .with_rejected_ttl_days(rejected_ttl_days),
    ) as Arc<dyn wc_agent::MemoryStore>);
    spec.memory_enabled = memory_enabled;
    spec.memory_extract = memory_enabled;
    let recall_setting = wc_core::settings::int_or(
        settings.get("memory.recall_max_tokens"),
        "memory.recall_max_tokens",
    )
    .max(0) as usize;
    // 注入不得超过统一压缩阈值（留出余量：最多占阈值的 1/4）。
    let threshold = spec.compaction.threshold(spec.context_window);
    spec.memory_recall_tokens = recall_setting.min(threshold / 4);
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
    spec.prompt_resources = crate::prompts::load_active(
        &state.paths,
        cwd.as_deref(),
        skills_enabled,
        templates_enabled,
    )
    .into_iter()
    .map(|resource| wc_agent::PromptResource {
        name: resource.name,
        kind: resource.kind,
        description: resource.description,
        body: resource.body,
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
                registry.register(tool);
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
        tracing::info!(
            session = %session_owned,
            run = %run_owned,
            "运行开始"
        );
        let outcome = wc_agent::execute(spec).await;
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
        state_clone.runs.finish(&session_owned);
    });
}

// ---------------------------------------------------------------- 鉴权信息

/// `GET /api/auth/me`：本地单用户身份 + CSRF token（前端启动时拿一次）。
pub async fn auth_me(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<AuthUser>,
) -> Result<Json<Value>, HttpError> {
    let user_count = state.store.user_count().await.unwrap_or(0);
    let auth_required = state.auth_required();
    let needs_setup = auth_required && user_count == 0;
    Ok(Json(json!({
        "user": if user.authenticated {
            json!({ "name": user.name, "role": "admin" })
        } else {
            Value::Null
        },
        "authenticated": user.authenticated,
        "via": user.via,
        "auth": state.auth_mode.as_str(),
        "auth_required": auth_required,
        "needs_setup": needs_setup,
        "csrfToken": state.csrf_token,
        "loopback": state.bound_to_loopback(),
    })))
}

/// 用户名规则：3–32 位，字母数字与 `_ . -`。
fn validate_username(raw: &str) -> Result<String, HttpError> {
    let username = raw.trim();
    let valid = (3..=32).contains(&username.len())
        && username
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'));
    if !valid {
        return Err(validation(vec![FieldProblem::new(
            "username",
            "用户名需 3–32 位，只允许字母、数字与 _ . -",
        )]));
    }
    Ok(username.to_string())
}

/// 口令规则：至少 10 位。
fn validate_password(password: &str) -> Result<(), HttpError> {
    if password.chars().count() < 10 {
        return Err(validation(vec![FieldProblem::new(
            "password",
            "口令至少 10 位",
        )]));
    }
    Ok(())
}

/// 签发一条 Web 会话，返回 `Set-Cookie` 值。
/// 是否应该给 cookie 加 `Secure`：仅当配置了 `trusted_proxies` 且反代声明 `X-Forwarded-Proto: https`。
fn wants_secure_cookie(state: &AppState, headers: &HeaderMap) -> bool {
    state.trust_forwarded_proto
        && headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("https"))
}

async fn issue_session(
    state: &Arc<AppState>,
    user_id: i64,
    secure: bool,
) -> Result<String, HttpError> {
    let now = wc_core::clock::now_ms();
    let _ = state
        .store
        .purge_expired_web_sessions(&wc_core::clock::format_ms(now))
        .await;
    let token = crate::auth::random_token(32)
        .map_err(|message| HttpError::new(ErrorCode::Internal, message))?;
    let hash = crate::auth::token_hash(&token);
    let expires = wc_core::clock::format_ms(crate::auth::session_expiry_ms(now));
    state
        .store
        .create_web_session(&hash, user_id, &expires)
        .await?;
    Ok(crate::auth::session_cookie(
        &token,
        crate::auth::SESSION_TTL_DAYS * 24 * 3600,
        secure,
    ))
}

fn with_cookie(mut response: Response, cookie: &str) -> Response {
    match HeaderValue::from_str(cookie) {
        Ok(value) => {
            response.headers_mut().insert(header::SET_COOKIE, value);
            response
        }
        Err(_) => response,
    }
}

/// `POST /api/setup` 的请求体。
#[derive(Debug, Deserialize)]
pub struct SetupBody {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub setup_token: String,
}

/// `POST /api/setup`：首次创建管理员（需登录模式且尚无账户）。
///
/// 需要 `keys/setup-token` 里的一次性令牌（服务启动时生成并打印到控制台），
/// 防止「第一个访问者就成为管理员」。
pub async fn setup(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<SetupBody>,
) -> Result<Response, HttpError> {
    if !state.auth_required() {
        return Err(HttpError::new(
            ErrorCode::Forbidden,
            "当前为免登录模式（回环绑定且 auth=auto），不需要 setup",
        ));
    }
    if state.store.user_count().await? > 0 {
        return Err(HttpError::new(
            ErrorCode::SetupDone,
            "已存在管理员账户，请直接登录",
        ));
    }
    let Some(expected) = state.setup_token.clone() else {
        return Err(HttpError::new(
            ErrorCode::SetupRequired,
            "未找到一次性 setup token（看服务启动输出里打印的令牌）",
        ));
    };
    if !crate::auth::constant_time_eq(body.setup_token.trim(), &expected) {
        return Err(HttpError::new(
            ErrorCode::BadCredentials,
            "setup token 不正确",
        ));
    }
    let username = validate_username(&body.username)?;
    validate_password(&body.password)?;
    let hash = crate::auth::hash_password(&body.password)
        .map_err(|message| HttpError::new(ErrorCode::Internal, message))?;
    let user_id = state.store.create_user(&username, &hash).await?;
    // 消费掉一次性令牌
    let _ = std::fs::remove_file(&state.paths.setup_token);
    let cookie = issue_session(&state, user_id, wants_secure_cookie(&state, &headers)).await?;
    let response = (
        StatusCode::CREATED,
        Json(json!({
            "user": { "name": username, "role": "admin" },
            "csrfToken": state.csrf_token,
        })),
    )
        .into_response();
    Ok(with_cookie(response, &cookie))
}

/// `POST /api/auth/login` 的请求体。
#[derive(Debug, Deserialize)]
pub struct LoginBody {
    pub username: String,
    pub password: String,
}

/// `POST /api/auth/login`：口令登录（Argon2id 校验 + 失败限速 + 会话 cookie）。
pub async fn login(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Result<Response, HttpError> {
    let secure_cookie = wants_secure_cookie(&state, &headers);
    if !state.auth_required() {
        return Ok(Json(json!({
            "user": { "name": "local", "role": "admin" },
            "csrfToken": state.csrf_token,
        }))
        .into_response());
    }
    let username = body.username.trim().to_string();
    if let Err(retry_after) = state.login_limiter.check(&username) {
        let mut response = HttpError::new(
            ErrorCode::RateLimited,
            format!("登录失败次数过多，请 {retry_after} 秒后再试"),
        )
        .into_response();
        if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return Ok(response);
    }
    let user = state.store.find_user(&username).await?;
    // 用户不存在也跑一次 Argon2id 校验：避免通过响应耗时枚举用户名。
    if user.is_none() {
        let password = body.password.clone();
        let _ = tokio::task::spawn_blocking(move || crate::auth::dummy_verify(&password)).await;
    }
    let matched = user
        .as_ref()
        .is_some_and(|record| crate::auth::verify_password(&record.password_hash, &body.password));
    let Some(user) = user.filter(|_| matched) else {
        state.login_limiter.record_failure(&username);
        tracing::warn!(user = %username, "auth.login.failed");
        return Err(HttpError::new(
            ErrorCode::BadCredentials,
            "用户名或密码错误",
        ));
    };
    state.login_limiter.clear(&username);
    let cookie = issue_session(&state, user.id, secure_cookie).await?;
    let response = Json(json!({
        "user": { "name": user.username, "role": "admin" },
        "csrfToken": state.csrf_token,
    }))
    .into_response();
    Ok(with_cookie(response, &cookie))
}

/// `POST /api/auth/logout`：删会话 + 清 cookie。
pub async fn logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, HttpError> {
    if let Some(cookie) = headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        && let Some(token) = crate::auth::cookie_value(cookie, crate::auth::SESSION_COOKIE)
    {
        let _ = state
            .store
            .delete_web_session(&crate::auth::token_hash(&token))
            .await;
        tracing::info!("auth.logout");
    }
    let response = Json(json!({ "loggedOut": true })).into_response();
    let secure = wants_secure_cookie(&state, &headers);
    Ok(with_cookie(
        response,
        &crate::auth::clear_session_cookie(secure),
    ))
}

/// `POST /api/auth/password` 的请求体。
#[derive(Debug, Deserialize)]
pub struct ChangePasswordBody {
    pub current_password: String,
    pub new_password: String,
}

/// `POST /api/auth/password`：改口令（需已登录；成功后旧会话全部失效，当前会话换新 cookie）。
pub async fn change_password(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<AuthUser>,
    headers: HeaderMap,
    Json(body): Json<ChangePasswordBody>,
) -> Result<Response, HttpError> {
    if !state.auth_required() {
        return Err(HttpError::new(
            ErrorCode::Forbidden,
            "免登录模式没有本地口令可改（非回环绑定或 auth=required 才有账户）",
        ));
    }
    if !user.authenticated || user.via != "session" {
        return Err(HttpError::new(
            ErrorCode::Unauthorized,
            "改口令需要用会话 cookie 登录后操作",
        ));
    }
    validate_password(&body.new_password)?;
    let record = state
        .store
        .find_user(&user.name)
        .await?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "账户不存在"))?;
    if !crate::auth::verify_password(&record.password_hash, &body.current_password) {
        tracing::warn!(user = %user.name, "auth.password.failed");
        return Err(HttpError::new(ErrorCode::BadCredentials, "当前口令不正确"));
    }
    let hash = crate::auth::hash_password(&body.new_password)
        .map_err(|message| HttpError::new(ErrorCode::Internal, message))?;
    state.store.update_user_password(&user.name, &hash).await?;
    state.store.delete_user_web_sessions(record.id).await?;
    let cookie = issue_session(&state, record.id, wants_secure_cookie(&state, &headers)).await?;
    tracing::info!(user = %user.name, "auth.password.changed");
    let response = Json(json!({ "changed": true })).into_response();
    Ok(with_cookie(response, &cookie))
}

// ---------------------------------------------------------------- 会话

/// `GET /api/sessions?limit=`
pub async fn list_sessions(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(50);
    let sessions = state
        .store
        .list_sessions(limit)
        .await
        .map_err(HttpError::from)?;
    let views: Vec<Value> = sessions
        .into_iter()
        .map(|session| session_view(&state, session))
        .collect();
    Ok(Json(json!({ "sessions": views })))
}

/// `POST /api/sessions`
pub async fn create_session(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateSessionBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let id = wc_core::ids::new_id("s");
    let title = body
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let cwd = match body.cwd.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        Some(cwd) => Some(cwd.to_string()),
        None => {
            // `workspace.default_cwd`：新建会话未指定 cwd 时的默认工作目录（无效则报 400，不默默忽略）
            let settings = settings_map(&state).await?;
            let default_cwd = settings
                .get("workspace.default_cwd")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|cwd| !cwd.is_empty())
                .map(str::to_string);
            if let Some(default_cwd) = &default_cwd
                && !std::path::Path::new(default_cwd).is_dir()
            {
                return Err(validation(vec![FieldProblem::new(
                    "cwd",
                    format!("默认工作目录（workspace.default_cwd）不存在: {default_cwd}"),
                )]));
            }
            default_cwd
        }
    };
    if let Some(cwd) = cwd.as_deref()
        && !std::path::Path::new(cwd).is_dir()
    {
        return Err(validation(vec![FieldProblem::new(
            "cwd",
            format!("工作目录不存在: {cwd}"),
        )]));
    }
    state
        .store
        .create_session(&id, title, cwd.as_deref())
        .await
        .map_err(HttpError::from)?;
    let session = state
        .store
        .get_session(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| session_not_found(&id))?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "session": session_view(&state, session) })),
    ))
}

/// `GET /api/sessions/{id}`
pub async fn get_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let session = state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| session_not_found(&session_id))?;
    let mut view = session_view(&state, session);
    // 会话级用量与预算（聊天页预算条用，§5.3）
    let spent = state
        .store
        .session_spent_tokens(&session_id)
        .await
        .unwrap_or(0)
        .max(0) as u64;
    let budget_tokens = settings_map(&state)
        .await
        .ok()
        .map(|settings| {
            settings::int_or(settings.get("limits.budget_tokens"), "limits.budget_tokens").max(0)
                as u64
        })
        .unwrap_or(0);
    view["spent_tokens"] = json!(spent);
    view["budget_tokens"] = json!(budget_tokens);
    Ok(Json(json!({ "session": view })))
}

/// `PATCH /api/sessions/{id}`
pub async fn rename_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<RenameSessionBody>,
) -> Result<Json<Value>, HttpError> {
    let title = match body.title.as_deref().map(str::trim) {
        Some("") => {
            return Err(validation(vec![FieldProblem::new("title", "标题不能为空")]));
        }
        Some(title) => Some(title.to_string()),
        None => None,
    };
    let cwd_change = body.cwd.as_deref().map(str::trim).map(str::to_string);
    if let Some(cwd) = cwd_change.as_deref().filter(|cwd| !cwd.is_empty())
        && !std::path::Path::new(cwd).is_dir()
    {
        return Err(validation(vec![FieldProblem::new(
            "cwd",
            format!("工作目录不存在: {cwd}"),
        )]));
    }
    if title.is_none() && cwd_change.is_none() {
        return Err(validation(vec![FieldProblem::new(
            "title",
            "至少提供 title 或 cwd",
        )]));
    }
    if let Some(title) = title.as_deref() {
        let updated = state
            .store
            .rename_session(&session_id, title)
            .await
            .map_err(HttpError::from)?;
        if !updated {
            return Err(session_not_found(&session_id));
        }
    }
    if let Some(cwd) = cwd_change.as_deref() {
        let cwd_value = (!cwd.is_empty()).then_some(cwd);
        let updated = state
            .store
            .update_session_cwd(&session_id, cwd_value)
            .await
            .map_err(HttpError::from)?;
        if !updated {
            return Err(session_not_found(&session_id));
        }
    }
    let session = state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| session_not_found(&session_id))?;
    Ok(Json(json!({ "session": session_view(&state, session) })))
}

/// `DELETE /api/sessions/{id}`
pub async fn delete_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    if state.runs.cancel(&session_id) {
        tracing::info!(%session_id, "删除会话前取消活动运行");
    }
    let deleted = state
        .store
        .delete_session(&session_id)
        .await
        .map_err(HttpError::from)?;
    if !deleted {
        return Err(session_not_found(&session_id));
    }
    state.runs.finish(&session_id);
    drop_gate(&state, &session_id);
    state.questions.cancel_for_session(&session_id);
    let _ = state.store.cancel_pending_questions(&session_id).await;
    Ok(Json(json!({ "deleted": true })))
}

// ---------------------------------------------------------------- 消息与运行

/// `GET /api/sessions/{id}/messages?limit=`
pub async fn session_messages(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    if state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .is_none()
    {
        return Err(session_not_found(&session_id));
    }
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(100);
    let rows = state
        .store
        .history(&session_id, limit)
        .await
        .map_err(HttpError::from)?;
    let messages: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let content = MessageContent::from_json(&row.content_json);
            json!({
                "id": row.id,
                "channel_seq": row.channel_seq,
                "run_id": row.run_id,
                "role": row.role,
                "content": content,
                "provider": row.provider,
                "model": row.model,
                "agent_role": row.agent_role,
                "created_at": row.created_at,
            })
        })
        .collect();
    Ok(Json(json!({ "messages": messages })))
}

/// `POST /api/sessions/{id}/messages`：发消息并启动运行。
pub async fn post_message(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<PostMessageBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let content = body.content.trim().to_string();
    // 纯附件消息（content 为空但有 attachments）是合法的；两边都空才拒。
    if content.is_empty() && body.attachments.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "content",
            "消息内容不能为空（没有附件时必须写正文）",
        )]));
    }
    let session = state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| session_not_found(&session_id))?;

    if state.runs.is_running(&session_id) || session.active_run_id.is_some() {
        return Err(HttpError(ApiError::new(
            ErrorCode::ActiveRun,
            "该会话已有活动运行：等它结束，或用 /steer 插话、/cancel 取消",
        )));
    }

    // 先把运行时（含 Provider）组装好：配置问题应该在发消息时就报错，而不是进运行后才失败。
    let runtime = load_runtime(&state, Some(&session_id)).await?;
    let provider = executor_provider_for(&state, &runtime).await?;
    let settings = settings_map(&state).await?;
    let prior_spent = state
        .store
        .session_spent_tokens(&session_id)
        .await
        .unwrap_or(0)
        .max(0) as u64;
    let workdir = workdir_for(&session)?;

    // 附件（§5.7）：图片在无多模态输入路径时替为占位文本；文本类截断后嵌入正文。
    let mut content = content;
    let mut attached_rows = Vec::new();
    let mut placeholders = 0usize;
    for attachment_id in &body.attachments {
        let row = state
            .store
            .get_attachment(attachment_id)
            .await
            .map_err(HttpError::from)?
            .filter(|row| row.session_id == session_id)
            .ok_or_else(|| {
                validation(vec![FieldProblem::new(
                    "attachments",
                    format!("附件不存在或不属于本会话: {attachment_id}"),
                )])
            })?;
        if row.mime.starts_with("image/") {
            content.push_str(&format!("\n[image: {}, {} bytes]", row.name, row.bytes));
            placeholders += 1;
        } else {
            let bytes = std::fs::read(state.paths.files_dir.join(&row.sha256)).unwrap_or_default();
            let text: String = String::from_utf8_lossy(&bytes).chars().take(4000).collect();
            content.push_str(&format!(
                "\n[附件: {}（{}，{} bytes）]\n{}\n[/附件: {}]",
                row.name, row.mime, row.bytes, text, row.name
            ));
        }
        attached_rows.push(row);
    }
    if placeholders > 0 {
        let _ = state
            .writer
            .publish_ack(wc_store::chat::notice(
                &session_id,
                "attachment.placeholder",
                &format!("{placeholders} 个图片附件已替换为占位文本（[image: 名称, 字节数]）"),
                "info",
            ))
            .await;
    }
    // 附件写入证据库（`evidence.kind = attachment`，§5.7）：附件可被证据引用/导出。
    for row in &attached_rows {
        let Ok(bytes) = std::fs::read(state.paths.files_dir.join(&row.sha256)) else {
            continue;
        };
        if let Err(error) = state
            .store
            .write_evidence(
                &state.paths.evidence_dir,
                wc_store::NewEvidence {
                    session_id: session_id.clone(),
                    run_id: None,
                    tool_call_id: None,
                    kind: "attachment".to_string(),
                    bytes,
                    mime: Some(row.mime.clone()),
                    meta_json: Some(
                        json!({ "attachment_id": row.id, "name": row.name, "sha256": row.sha256 })
                            .to_string(),
                    ),
                },
            )
            .await
        {
            tracing::warn!(%error, attachment = %row.id, "附件证据落盘失败");
        }
    }

    let message = state
        .store
        .append_message(
            &session_id,
            None,
            "user",
            &MessageContent::text(&content).to_json(),
            None,
            None,
            None,
        )
        .await
        .map_err(HttpError::from)?;

    for row in &attached_rows {
        let _ = state
            .store
            .attach_attachment_to_message(&row.id, message.id)
            .await;
    }

    let Some(run) = state
        .store
        .create_run(&session_id, &content)
        .await
        .map_err(HttpError::from)?
    else {
        return Err(HttpError(ApiError::new(
            ErrorCode::ActiveRun,
            "该会话已有活动运行",
        )));
    };

    spawn_run(
        &state,
        &session_id,
        &run.id,
        workdir,
        provider,
        runtime,
        settings,
        None,
        prior_spent,
        state
            .store
            .get_session_target_scope(&session_id)
            .await
            .unwrap_or(None),
        None,
    );

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "run_id": run.id,
            "message_id": message.id,
            "channel_seq": message.channel_seq,
        })),
    ))
}

/// `POST /api/sessions/{id}/cancel`
pub async fn cancel_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    if state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .is_none()
    {
        return Err(session_not_found(&session_id));
    }
    let cancelled = state.runs.cancel(&session_id);
    state.questions.cancel_for_session(&session_id);
    let _ = state.store.cancel_pending_questions(&session_id).await;
    Ok(Json(json!({ "cancelled": cancelled })))
}

/// `POST /api/sessions/{id}/steer`
pub async fn steer_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<QueueInputBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    queue_input(&state, &session_id, "steer", &body.content).await
}

/// `POST /api/sessions/{id}/followup`
pub async fn followup_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<QueueInputBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    queue_input(&state, &session_id, "followup", &body.content).await
}

async fn queue_input(
    state: &Arc<AppState>,
    session_id: &str,
    kind: &str,
    content: &str,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let content = content.trim();
    if content.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "content",
            "内容不能为空",
        )]));
    }
    let session = state
        .store
        .get_session(session_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| session_not_found(session_id))?;
    if !state.runs.is_running(session_id) && session.active_run_id.is_none() {
        return Err(HttpError(ApiError::new(
            ErrorCode::Conflict,
            format!("该会话没有活动运行，{kind} 无意义：直接 POST /messages"),
        )));
    }
    let id = state
        .store
        .enqueue_input(
            session_id,
            session.active_run_id.as_deref(),
            kind,
            &MessageContent::text(content).to_json(),
        )
        .await
        .map_err(HttpError::from)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "queued_id": id, "kind": kind })),
    ))
}

/// `POST /api/sessions/{id}/resume`：为被中断的会话再开一个运行（M1 简化版）。
pub async fn resume_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<ResumeBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let session = state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| session_not_found(&session_id))?;
    if state.runs.is_running(&session_id) || session.active_run_id.is_some() {
        return Err(HttpError(ApiError::new(
            ErrorCode::ActiveRun,
            "该会话已有活动运行，无需恢复",
        )));
    }
    let runtime = load_runtime(&state, Some(&session_id)).await?;
    let settings = settings_map(&state).await?;
    let provider = executor_provider_for(&state, &runtime).await?;
    let workdir = workdir_for(&session)?;

    // 从最近一次检查点里取计划 id：已完成节点不重放（M3）。
    let resume_plan_id = state
        .store
        .latest_checkpoint(&session_id)
        .await
        .ok()
        .flatten()
        .and_then(|checkpoint| {
            serde_json::from_str::<serde_json::Value>(&checkpoint)
                .ok()
                .and_then(|value| value.get("plan_id")?.as_str().map(str::to_string))
        });
    let prior_spent = state
        .store
        .session_spent_tokens(&session_id)
        .await
        .unwrap_or(0)
        .max(0) as u64;

    let goal = body
        .goal
        .as_deref()
        .map(str::trim)
        .filter(|goal| !goal.is_empty())
        .unwrap_or("继续上一次被中断的任务")
        .to_string();

    let message = state
        .store
        .append_message(
            &session_id,
            None,
            "user",
            &MessageContent::text(&goal).to_json(),
            None,
            None,
            None,
        )
        .await
        .map_err(HttpError::from)?;
    let Some(run) = state
        .store
        .create_run(&session_id, &goal)
        .await
        .map_err(HttpError::from)?
    else {
        return Err(HttpError(ApiError::new(
            ErrorCode::ActiveRun,
            "该会话已有活动运行",
        )));
    };
    spawn_run(
        &state,
        &session_id,
        &run.id,
        workdir,
        provider,
        runtime,
        settings,
        resume_plan_id,
        prior_spent,
        state
            .store
            .get_session_target_scope(&session_id)
            .await
            .unwrap_or(None),
        None,
    );
    Ok((
        StatusCode::CREATED,
        Json(json!({ "run_id": run.id, "message_id": message.id })),
    ))
}

/// `GET /api/runs/{id}`
pub async fn get_run(
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let run = state
        .store
        .get_run(&run_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("运行不存在: {run_id}"),
            ))
        })?;
    let tool_calls = state
        .store
        .tool_calls_for_run(&run_id)
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({ "run": run, "tool_calls": tool_calls })))
}

// ---------------------------------------------------------------- 通道查询

/// `GET /api/sessions/{id}/channel?channel=&kind=&task_id=&corr_id=&after=&limit=`
pub async fn session_channel(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    if state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .is_none()
    {
        return Err(session_not_found(&session_id));
    }
    let after = query
        .get("after")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(50)
        .min(500);

    let channel = match query.get("channel").map(String::as_str) {
        None | Some("") => None,
        Some(text) => Some(Channel::parse(text).ok_or_else(|| {
            validation(vec![FieldProblem::new(
                "channel",
                format!("channel 只支持 plan/execution/eval/context/system，得到 {text}"),
            )])
        })?),
    };
    let filter = ChannelFilter {
        channel,
        kind: query.get("kind").cloned().filter(|value| !value.is_empty()),
        task_id: query
            .get("task_id")
            .cloned()
            .filter(|value| !value.is_empty()),
        corr_id: query
            .get("corr_id")
            .cloned()
            .filter(|value| !value.is_empty()),
    };

    let messages = state
        .store
        .read_after(&session_id, after, &filter, limit)
        .await
        .map_err(|error| HttpError(ApiError::new(ErrorCode::Internal, error.to_string())))?;
    let next_after = messages.last().map(|message| message.seq).unwrap_or(after);
    Ok(Json(json!({
        "messages": messages,
        "count": messages.len(),
        "next_after": next_after,
    })))
}

// ---------------------------------------------------------------- 模型 Profile

/// `GET /api/model-profiles`
pub async fn list_profiles(State(state): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    let profiles = state.store.list_profiles().await.map_err(HttpError::from)?;
    let active = state
        .store
        .active_profile_name()
        .await
        .map_err(HttpError::from)?
        .filter(|name| !name.trim().is_empty());
    let active_names = state
        .store
        .active_profile_names()
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({
        "profiles": profiles,
        "active": active,
        "active_names": active_names,
    })))
}

/// `POST /api/model-profiles`
pub async fn create_profile(
    State(state): State<Arc<AppState>>,
    Json(input): Json<ProfileInput>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let min_local_context_window = settings_map(&state)
        .await
        .map(|settings| {
            wc_core::settings::int_or(
                settings.get("executor.local_min_context_window"),
                "executor.local_min_context_window",
            )
            .max(1) as u32
        })
        .unwrap_or(wc_core::profile::LOCAL_MIN_CONTEXT_WINDOW);
    let problems = input.validate_with_min_window(min_local_context_window);
    if !problems.is_empty() {
        return Err(validation(problems));
    }
    let profile = state
        .store
        .create_profile(input, &state.secrets)
        .await
        .map_err(profile_store_error)?;
    Ok((StatusCode::CREATED, Json(json!({ "profile": profile }))))
}

/// `PATCH /api/model-profiles/{id}`
pub async fn update_profile(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<ProfileInput>,
) -> Result<Json<Value>, HttpError> {
    let min_local_context_window = settings_map(&state)
        .await
        .map(|settings| {
            wc_core::settings::int_or(
                settings.get("executor.local_min_context_window"),
                "executor.local_min_context_window",
            )
            .max(1) as u32
        })
        .unwrap_or(wc_core::profile::LOCAL_MIN_CONTEXT_WINDOW);
    let problems = input.validate_with_min_window(min_local_context_window);
    if !problems.is_empty() {
        return Err(validation(problems));
    }
    let profile = state
        .store
        .update_profile(id, input, &state.secrets)
        .await
        .map_err(profile_store_error)?;
    Ok(Json(json!({ "profile": profile })))
}

/// `DELETE /api/model-profiles/{id}`
pub async fn delete_profile(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, HttpError> {
    let deleted = state
        .store
        .delete_profile(id)
        .await
        .map_err(HttpError::from)?;
    if !deleted {
        return Err(HttpError(ApiError::new(
            ErrorCode::NotFound,
            format!("profile 不存在: {id}"),
        )));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// `POST /api/model-profiles/{id}/test`
pub async fn test_profile(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, HttpError> {
    let profile = state
        .store
        .get_profile(id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("profile 不存在: {id}"),
            ))
        })?;
    let api_key = state
        .store
        .api_key_for(id, &state.secrets)
        .await
        .map_err(HttpError::from)?;
    let provider = build_provider(&profile, api_key)
        .map_err(|error| HttpError(ApiError::new(error.code(), error.summary())))?;
    let report = test_connectivity(&provider, &profile.model).await;
    Ok(Json(json!({ "report": report })))
}

/// `POST /api/model-profiles/{id}/activate`
pub async fn activate_profile(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, HttpError> {
    let profile = state
        .store
        .get_profile(id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("profile 不存在: {id}"),
            ))
        })?;
    // 多模型同时激活：把该 profile 加入激活集合，并设为默认（新会话/未绑定角色兑底）。
    let mut names = state
        .store
        .active_profile_names()
        .await
        .map_err(HttpError::from)?;
    if !names.iter().any(|name| name == &profile.name) {
        names.push(profile.name.clone());
    }
    state
        .store
        .set_active_profile_names(&names, Some(&profile.name))
        .await
        .map_err(HttpError::from)?;
    Ok(Json(
        json!({ "active": profile.name, "active_names": names }),
    ))
}

/// `DELETE /api/model-profiles/{id}/activate`：取消激活一个 profile（支持多模型同时激活）。
pub async fn deactivate_profile(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, HttpError> {
    let profile = state
        .store
        .get_profile(id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("profile 不存在: {id}"),
            ))
        })?;
    let current_default = state
        .store
        .active_profile_name()
        .await
        .map_err(HttpError::from)?;
    let mut names = state
        .store
        .active_profile_names()
        .await
        .map_err(HttpError::from)?;
    names.retain(|name| name != &profile.name);
    let default = match current_default.as_deref() {
        Some(name) if names.iter().any(|item| item == name) => Some(name.to_string()),
        _ => names.first().cloned(),
    };
    state
        .store
        .set_active_profile_names(&names, default.as_deref())
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({ "active": default, "active_names": names })))
}

// ---------------------------------------------------------------- 角色与设置（M2）

/// `PUT /api/roles` 的请求体。
#[derive(Debug, Deserialize)]
pub struct RolesBody {
    pub bindings: Vec<RoleBinding>,
}

/// `GET /api/roles`：当前绑定 + 可选的 profile 列表 + 每个角色解析出来的降级链。
pub async fn list_roles(State(state): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    let bindings = state
        .store
        .list_role_bindings()
        .await
        .map_err(HttpError::from)?;
    let profiles = state.store.list_profiles().await.map_err(HttpError::from)?;
    let active = state
        .store
        .active_profile_name()
        .await
        .map_err(HttpError::from)?;
    let active_names = state
        .store
        .active_profile_names()
        .await
        .map_err(HttpError::from)?;
    let available: Vec<String> = profiles
        .iter()
        .filter(|profile| profile.enabled)
        .map(|profile| profile.name.clone())
        .collect();

    let chains: Vec<Value> = Role::ALL
        .iter()
        .map(|role| {
            let chain =
                wc_core::roles::resolve_chain(*role, &bindings, active.as_deref(), &available);
            json!({
                "role": role.as_str(),
                "chain": chain.targets.iter().map(|target| target.profile.clone()).collect::<Vec<_>>(),
                "missing": chain.missing,
                "truncated": chain.truncated,
            })
        })
        .collect();

    Ok(Json(json!({
        "bindings": bindings,
        "profiles": profiles
            .iter()
            .map(|profile| json!({
                "name": profile.name,
                "model": profile.model,
                "protocol": profile.protocol.as_str(),
                "is_local": profile.is_local(),
                "enabled": profile.enabled,
                "context_window": profile.context_window,
                "has_key": profile.has_key,
            }))
            .collect::<Vec<_>>(),
        "active": active,
        "active_names": active_names,
        "roles": Role::ALL.iter().map(|role| role.as_str()).collect::<Vec<_>>(),
        "chains": chains,
    })))
}

/// `PUT /api/roles`：整体替换角色绑定（先逐项校验）。
pub async fn put_roles(
    State(state): State<Arc<AppState>>,
    Json(body): Json<RolesBody>,
) -> Result<Json<Value>, HttpError> {
    let profiles = state.store.list_profiles().await.map_err(HttpError::from)?;
    let problems = validate_bindings(&body.bindings, &profiles);
    if !problems.is_empty() {
        return Err(validation(problems));
    }
    state
        .store
        .replace_role_bindings(body.bindings)
        .await
        .map_err(profile_store_error)?;
    list_roles(State(state)).await
}

/// `GET /api/settings`：全部设置项（值 + 来源 + 默认值 + 范围 + 说明）。
pub async fn get_settings(State(state): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    let snapshot = state
        .store
        .settings_snapshot()
        .await
        .map_err(HttpError::from)?;
    let items: Vec<Value> = snapshot
        .iter()
        .map(|(key, value, source)| {
            let spec = settings::spec(key);
            json!({
                "key": key,
                "value": value,
                "source": source,
                "default": spec.map(|spec| (spec.default)()),
                "kind": match spec.map(|spec| spec.kind) {
                    Some(settings::SettingKind::Int) => "int",
                    Some(settings::SettingKind::Bool) => "bool",
                    Some(settings::SettingKind::Enum) => "enum",
                    _ => "str",
                },
                "min": spec.and_then(|spec| spec.min),
                "max": spec.and_then(|spec| spec.max),
                "values": spec.map(|spec| spec.values.to_vec()).unwrap_or_default(),
                "description": spec.map(|spec| spec.description).unwrap_or(""),
            })
        })
        .collect();
    Ok(Json(json!({ "items": items, "warnings": [] })))
}

/// `PUT /api/settings`：请求体 `{ "patch": { "key": value } }`（不存在的键拒绝）。
pub async fn put_settings(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let Some(patch_obj) = body.get("patch").and_then(|value| value.as_object()) else {
        return Err(validation(vec![FieldProblem::new(
            "patch",
            "请求体需要 patch 对象（{ \"patch\": { \"key\": value } }）",
        )]));
    };
    let patch: Vec<(String, Value)> = patch_obj
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let problems = settings::validate_patch(&patch);
    if !problems.is_empty() {
        return Err(validation(problems));
    }
    // 规则类设置写入前严格校验（JSON 语法 + 正则可编译 + argv 非空）：
    // 不允许存进一个到运行时才默默 fail-closed 的坏配置。
    let mut extra_problems = Vec::new();
    for key in ["tools.approval_rules", "tools.deny_rules"] {
        if let Some(Value::String(text)) = patch_obj.get(key)
            && let Err(message) = wc_tools::parse_rules_strict(text)
        {
            extra_problems.push(FieldProblem::new(key, message));
        }
    }
    if let Some(Value::String(text)) = patch_obj.get("tools.disabled")
        && let Err(message) = parse_disabled_tools_strict(text)
    {
        extra_problems.push(FieldProblem::new("tools.disabled", message));
    }
    if let Some(Value::String(text)) = patch_obj.get("tools.policies")
        && let Err(message) = wc_tools::parse_tool_policies_strict(text)
    {
        extra_problems.push(FieldProblem::new("tools.policies", message));
    }
    if let Some(Value::String(text)) = patch_obj.get("tools.target_scope")
        && let Err(message) = wc_tools::TargetScope::parse_json(text)
    {
        extra_problems.push(FieldProblem::new("tools.target_scope", message));
    }
    if !extra_problems.is_empty() {
        return Err(validation(extra_problems));
    }
    state
        .store
        .set_settings(patch)
        .await
        .map_err(HttpError::from)?;
    get_settings(State(state)).await
}

/// `GET /api/approvals/history?session_id=&limit=`：审批决定审计（含 decided_by）。
pub async fn list_approval_history(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let session_id = query
        .get("session_id")
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty());
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(50);
    let decisions = state
        .store
        .list_approval_decisions(session_id, limit)
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({ "decisions": decisions })))
}

async fn session_scope_view(state: &Arc<AppState>, session_id: &str) -> Result<Value, HttpError> {
    let session = resolve_session(state, session_id).await?;
    let settings = settings_map(state).await?;
    let override_text = state
        .store
        .get_session_target_scope(&session.id)
        .await
        .map_err(HttpError::from)?;
    let global_text = settings
        .get("tools.target_scope")
        .and_then(|value| value.as_str())
        .unwrap_or("[]");
    let global_targets: Vec<String> = serde_json::from_str(global_text).unwrap_or_default();
    let override_targets: Option<Vec<String>> = override_text
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok());
    let effective_targets = override_targets
        .clone()
        .unwrap_or_else(|| global_targets.clone());
    let mode = settings
        .get("tools.target_scope_mode")
        .and_then(|value| value.as_str())
        .unwrap_or("approval");
    Ok(json!({
        "session_id": session.id,
        "targets": override_targets,
        "inherited": override_targets.is_none(),
        "global_targets": global_targets,
        "effective_targets": effective_targets,
        "mode": mode,
    }))
}

/// `GET /api/sessions/{id}/scope`：会话目标范围（覆盖 / 继承全局）。
pub async fn get_session_scope(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    Ok(Json(session_scope_view(&state, &session_id).await?))
}

/// `PUT /api/sessions/{id}/scope`：设置会话级目标范围覆盖（数组；空数组 = 显式不限制）。
pub async fn put_session_scope(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    let entries: Vec<String> =
        serde_json::from_value::<Vec<String>>(body.get("targets").cloned().unwrap_or(json!([])))
            .map_err(|error| {
                validation(vec![FieldProblem::new(
                    "targets",
                    format!("targets 必须是字符串数组：{error}"),
                )])
            })?;
    if let Err(message) = wc_tools::TargetScope::parse_entries(&entries) {
        return Err(validation(vec![FieldProblem::new("targets", message)]));
    }
    let text = serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string());
    state
        .store
        .set_session_target_scope(&session.id, Some(&text))
        .await
        .map_err(HttpError::from)?;
    if let Ok(mut guard) = state.gates.lock() {
        guard.remove(&session.id);
    }
    Ok(Json(session_scope_view(&state, &session.id).await?))
}

/// `DELETE /api/sessions/{id}/scope`：清除会话级覆盖，恢复继承全局 `tools.target_scope`。
pub async fn delete_session_scope(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    state
        .store
        .set_session_target_scope(&session.id, None)
        .await
        .map_err(HttpError::from)?;
    if let Ok(mut guard) = state.gates.lock() {
        guard.remove(&session.id);
    }
    Ok(Json(session_scope_view(&state, &session.id).await?))
}

/// `GET /api/usage?session_id=&run_id=`：按角色与本地/云端汇总的用量。
pub async fn get_usage(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let session_id = query.get("session_id").map(String::as_str);
    let run_id = query.get("run_id").map(String::as_str);
    let rows = state
        .store
        .usage_summary(session_id, run_id)
        .await
        .map_err(HttpError::from)?;
    let (local_percent, cloud_percent) = wc_store::usage::local_share_percent(&rows);
    let calls: i64 = rows.iter().map(|row| row.calls).sum();
    let input_tokens: i64 = rows.iter().map(|row| row.input_tokens).sum();
    let output_tokens: i64 = rows.iter().map(|row| row.output_tokens).sum();
    let cache_read_tokens: i64 = rows.iter().map(|row| row.cache_read_tokens).sum();
    let cost_usd: f64 = rows.iter().map(|row| row.cost_usd).sum();
    Ok(Json(json!({
        "rows": rows,
        "local_percent": local_percent,
        "cloud_percent": cloud_percent,
        "totals": {
            "calls": calls,
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
            "cache_read_tokens": cache_read_tokens,
            "cost_usd": (cost_usd * 1_000_000.0).round() / 1_000_000.0,
        },
    })))
}

fn profile_store_error(error: wc_store::StoreError) -> HttpError {
    let text = error.to_string();
    if text.contains("同名 profile") {
        return validation(vec![FieldProblem::new("name", text)]);
    }
    if text.contains("profile ") {
        return HttpError(ApiError::new(ErrorCode::NotFound, text));
    }
    HttpError::from(error)
}

// ---------------------------------------------------------------- 审批与项目信任（M4）

/// `GET /api/approvals?session_id=`：列出挂起的审批。
pub async fn list_approvals(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let session_filter = query.get("session_id").cloned();
    // 过期清理时限读当前设置（`tools.approval_timeout_seconds`），与 agent 侧的真实超时一致。
    let timeout = settings_map(&state)
        .await
        .map(|settings| {
            std::time::Duration::from_secs(
                settings::int_or(
                    settings.get("tools.approval_timeout_seconds"),
                    "tools.approval_timeout_seconds",
                )
                .max(1) as u64,
            )
        })
        .unwrap_or_else(|_| std::time::Duration::from_secs(600));
    let items: Vec<Value> = state
        .approvals
        .list_pending(timeout)
        .into_iter()
        .filter(|pending| match &session_filter {
            Some(session) => &pending.request.session_id == session,
            None => true,
        })
        .map(|pending| {
            json!({
                "approval_id": pending.request.approval_id,
                "session_id": pending.request.session_id,
                "run_id": pending.request.run_id,
                "tool_call_id": pending.request.tool_call_id,
                "tool_name": pending.request.tool_name,
                "args": pending.request.args,
                "args_hash": pending.request.args_hash,
                "risk": pending.request.risk,
                "rule_hit": pending.request.rule_hit,
                "scope_key": pending.request.scope_key,
                "created_at_ms": pending.created_at,
            })
        })
        .collect();
    Ok(Json(json!({ "approvals": items })))
}

/// `POST /api/approvals/{id}/decide` 的请求体。
#[derive(Debug, Deserialize)]
pub struct DecideApprovalBody {
    /// `allow_once` / `allow_session` / `deny`。
    pub decision: String,
    /// 必须回显挂起时的 `args_hash`（不匹配 → 409 `E_APPROVAL_STALE`）。
    pub args_hash: String,
}

/// `POST /api/approvals/{id}/decide`：人工做决定。
pub async fn decide_approval(
    State(state): State<Arc<AppState>>,
    Path(approval_id): Path<String>,
    Json(body): Json<DecideApprovalBody>,
) -> Result<Json<Value>, HttpError> {
    let Some(decision) = wc_tools::ApprovalDecision::parse(&body.decision) else {
        return Err(validation(vec![FieldProblem::new(
            "decision",
            "decision 只能是 allow_once / allow_session / deny",
        )]));
    };
    let summary = state
        .approvals
        .resolve(&approval_id, decision, &body.args_hash)
        .map_err(|error| {
            let api: ApiError = error.into();
            HttpError(api)
        })?;
    Ok(Json(json!({ "resolved": summary })))
}

/// `GET /api/trust`：项目目录信任记录。
pub async fn get_trust(State(state): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    Ok(Json(
        json!({ "trusted": crate::trust::read_trust(&state.paths) }),
    ))
}

/// `PUT /api/trust` 的请求体。
#[derive(Debug, Deserialize)]
pub struct TrustBody {
    pub dir: String,
    #[serde(default)]
    pub approve: bool,
}

/// `PUT /api/trust`：信任/撤销某个工作目录。
///
/// 信任键 = 规范化目录 + `sha256(项目配置内容)`；内容变了哈希就变，旧记录自动失效。
pub async fn put_trust(
    State(state): State<Arc<AppState>>,
    Json(body): Json<TrustBody>,
) -> Result<Json<Value>, HttpError> {
    let dir_text = body.dir.trim().to_string();
    if dir_text.is_empty() {
        return Err(validation(vec![FieldProblem::new("dir", "dir 不能为空")]));
    }
    let dir =
        std::fs::canonicalize(&dir_text).unwrap_or_else(|_| std::path::PathBuf::from(&dir_text));
    let records = if body.approve {
        crate::trust::approve(&state.paths, &dir)
    } else {
        crate::trust::revoke(&state.paths, &dir)
    }
    .map_err(|error| {
        HttpError::new(
            ErrorCode::HomeNotWritable,
            format!("写入 trust.json 失败: {error}"),
        )
    })?;
    Ok(Json(json!({ "trusted": records })))
}

// ---------------------------------------------------------------- 问答通道（§5.5）

/// `GET /api/questions?session_id=`：列出挂起的提问（顺带清理过期行）。
pub async fn list_questions(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let _ = state
        .store
        .prune_expired_questions(&wc_core::clock::now_rfc3339())
        .await;
    let session_filter = query.get("session_id").map(String::as_str);
    let timeout = settings_map(&state)
        .await
        .map(|settings| {
            std::time::Duration::from_secs(
                settings::int_or(
                    settings.get("limits.question_timeout_seconds"),
                    "limits.question_timeout_seconds",
                )
                .max(1) as u64,
            )
        })
        .unwrap_or_else(|_| std::time::Duration::from_secs(1800));
    let items: Vec<Value> = state
        .questions
        .list_pending(session_filter, timeout)
        .into_iter()
        .map(|pending| {
            json!({
                "question_id": pending.request.question_id,
                "session_id": pending.request.session_id,
                "run_id": pending.request.run_id,
                "tool_call_id": pending.request.tool_call_id,
                "prompt": pending.request.prompt,
                "expires_at_ms": pending.request.expires_at_ms,
                "created_at_ms": pending.created_at_ms,
            })
        })
        .collect();
    Ok(Json(json!({ "questions": items })))
}

/// `POST /api/questions/{id}/answer` 的请求体。
#[derive(Debug, Deserialize)]
pub struct AnswerQuestionBody {
    pub answer: String,
}

/// `POST /api/questions/{id}/answer`：回答一条挂起的提问。
pub async fn answer_question(
    State(state): State<Arc<AppState>>,
    Path(question_id): Path<String>,
    Json(body): Json<AnswerQuestionBody>,
) -> Result<Json<Value>, HttpError> {
    let answer = body.answer.trim().to_string();
    if answer.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "answer",
            "answer 不能为空",
        )]));
    }
    let summary = state
        .questions
        .answer(&question_id, answer)
        .map_err(|error| {
            let api: ApiError = error.into();
            HttpError(api)
        })?;
    Ok(Json(json!({ "resolved": summary })))
}

// ---------------------------------------------------------------- 记忆 L1–L3（M5）

/// `GET /api/memory?scope=&status=&session_id=&day=&kind=&q=&limit=`：列出/搜索记忆。
pub async fn list_memory(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let filter = wc_store::MemoryFilter {
        scope: query.get("scope").cloned(),
        status: query.get("status").cloned(),
        session_id: query.get("session_id").cloned(),
        day: query.get("day").cloned(),
        kind: query.get("kind").cloned(),
        query: query.get("q").cloned(),
        limit: query
            .get("limit")
            .and_then(|value| value.parse().ok())
            .unwrap_or(200),
    };
    let entries = crate::memory::list(&state.store, filter).await?;
    Ok(Json(json!({ "entries": entries })))
}

/// `POST /api/memory`：人工写一条记忆（直接 accepted；跨库重复会被拒）。
pub async fn remember_memory(
    State(state): State<Arc<AppState>>,
    Json(body): Json<crate::memory::RememberInput>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let entry = crate::memory::remember(&state.store, body).await?;
    Ok((StatusCode::CREATED, Json(json!({ "entry": entry }))))
}

/// `POST /api/memory/relate`：写一条实体关系（subject --predicate--> object）。
pub async fn relate_memory(
    State(state): State<Arc<AppState>>,
    Json(body): Json<crate::memory::RelateInput>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let entry = crate::memory::relate(&state.store, body).await?;
    Ok((StatusCode::CREATED, Json(json!({ "entry": entry }))))
}

/// `GET /api/memory/graph`：实体关系图（节点 + 边）。
pub async fn memory_graph(State(state): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    Ok(Json(crate::memory::graph(&state.store).await?))
}

/// `PATCH /api/memory/{id}`：编辑（长期条目会转回候选）。
pub async fn edit_memory(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<crate::memory::EditInput>,
) -> Result<Json<Value>, HttpError> {
    let entry = crate::memory::edit(&state.store, &id, body).await?;
    Ok(Json(json!({ "entry": entry })))
}

/// `DELETE /api/memory/{id}`。
pub async fn delete_memory(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let deleted = state
        .store
        .delete_memory(&id)
        .await
        .map_err(|error| HttpError(error.to_api()))?;
    if !deleted {
        return Err(HttpError::new(
            ErrorCode::NotFound,
            format!("记忆不存在: {id}"),
        ));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// `POST /api/memory/{id}/accept`：接受候选进长期库。
pub async fn accept_memory(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let entry = crate::memory::accept(&state.store, &id).await?;
    Ok(Json(json!({ "entry": entry })))
}

/// `POST /api/memory/{id}/reject`：拒绝候选。
pub async fn reject_memory(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let entry = crate::memory::reject(&state.store, &id).await?;
    Ok(Json(json!({ "entry": entry })))
}

/// `POST /api/memory/{id}/move` 的请求体。
#[derive(Debug, Deserialize)]
pub struct MoveMemoryBody {
    pub scope: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub day: Option<String>,
}

/// `POST /api/memory/{id}/move`：换库（撞上目标库同一条会被拒）。
pub async fn move_memory(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<MoveMemoryBody>,
) -> Result<Json<Value>, HttpError> {
    let Some(scope) = wc_agent::MemoryScope::parse(&body.scope) else {
        return Err(validation(vec![FieldProblem::new(
            "scope",
            "scope 只能是 session / daily / long_term",
        )]));
    };
    let entry = crate::memory::move_entry(
        &state.store,
        &id,
        scope,
        body.session_id.as_deref(),
        body.day.as_deref(),
    )
    .await?;
    Ok(Json(json!({ "entry": entry })))
}

// ---------------------------------------------------------------- 提示资源（§5.4）

/// 解析请求里的 cwd（缺省用会话 cwd；都没有则只看全局）。
/// 解析请求里的 cwd：给了就必须是已存在的目录（不再静默当没传）。
pub(crate) fn prompts_cwd(
    cwd: Option<&str>,
    session_cwd: Option<&str>,
) -> Result<Option<std::path::PathBuf>, HttpError> {
    let Some(text) = cwd
        .or(session_cwd)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    else {
        return Ok(None);
    };
    let path = std::path::PathBuf::from(text);
    if !path.is_dir() {
        return Err(validation(vec![FieldProblem::new(
            "cwd",
            format!("目录不存在: {text}"),
        )]));
    }
    Ok(Some(path))
}

/// `GET /api/skills?cwd=` 与 `GET /api/prompt-templates?cwd=` 共用实现。
async fn list_prompt_resources(
    state: &Arc<AppState>,
    query: &HashMap<String, String>,
    kind: &str,
) -> Result<Json<Value>, HttpError> {
    let settings = settings_map(state).await?;
    let skills_enabled = wc_core::settings::bool_or(
        settings.get("prompts.skills_enabled"),
        "prompts.skills_enabled",
    );
    let templates_enabled = wc_core::settings::bool_or(
        settings.get("prompts.templates_enabled"),
        "prompts.templates_enabled",
    );
    let cwd = prompts_cwd(
        query.get("cwd").map(String::as_str),
        query.get("session_id").map(String::as_str),
    )?;
    let resources: Vec<Value> = crate::prompts::list_all(
        &state.paths,
        cwd.as_deref(),
        skills_enabled,
        templates_enabled,
    )
    .into_iter()
    .filter(|resource| resource.kind == kind)
    .map(|resource| {
        json!({
            "name": resource.name,
            "kind": resource.kind,
            "description": resource.description,
            "source": resource.source,
            "path": resource.path,
            "active": resource.active,
            "trusted": resource.trusted,
        })
    })
    .collect();
    Ok(Json(json!({
        "resources": resources,
        "cwd_trusted": cwd
            .as_deref()
            .map(|dir| crate::trust::is_project_trusted(&state.paths, dir)),
    })))
}

/// `GET /api/skills?cwd=`
pub async fn list_skills(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    list_prompt_resources(&state, &query, "skill").await
}

/// `GET /api/prompt-templates?cwd=`
pub async fn list_prompt_templates(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    list_prompt_resources(&state, &query, "template").await
}

/// `POST /api/skills` 与 `POST /api/prompt-templates` 的请求体。
#[derive(Debug, Deserialize)]
pub struct SavePromptBody {
    pub name: String,
    pub content: String,
    /// `global`（默认）/ `project`
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

async fn save_prompt_resource(
    state: &Arc<AppState>,
    kind: &str,
    body: SavePromptBody,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let scope = body.scope.as_deref().unwrap_or("global");
    let cwd = prompts_cwd(body.cwd.as_deref(), None)?;
    let path = crate::prompts::save_resource(
        &state.paths,
        cwd.as_deref(),
        kind,
        scope,
        &body.name,
        &body.content,
    )
    .map_err(|message| {
        validation(vec![FieldProblem::new(
            if message.contains("内容") {
                "content"
            } else {
                "name"
            },
            message,
        )])
    })?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "saved": true, "path": path.to_string_lossy() })),
    ))
}

/// `POST /api/skills`
pub async fn save_skill(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SavePromptBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    save_prompt_resource(&state, "skill", body).await
}

/// `POST /api/prompt-templates`
pub async fn save_prompt_template(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SavePromptBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    save_prompt_resource(&state, "template", body).await
}

async fn delete_prompt_resource(
    state: &Arc<AppState>,
    path_name: &str,
    query: &HashMap<String, String>,
    kind: &str,
) -> Result<Json<Value>, HttpError> {
    let scope = query.get("scope").map(String::as_str).unwrap_or("global");
    let cwd = prompts_cwd(query.get("cwd").map(String::as_str), None)?;
    let removed =
        crate::prompts::delete_resource(&state.paths, cwd.as_deref(), kind, scope, path_name)
            .map_err(|message| HttpError::new(ErrorCode::Validation, message))?;
    if !removed {
        return Err(HttpError::new(
            ErrorCode::NotFound,
            format!("提示资源不存在: {path_name}"),
        ));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// `DELETE /api/skills/{name}?scope=&cwd=`
pub async fn delete_skill(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    delete_prompt_resource(&state, &name, &query, "skill").await
}

/// `DELETE /api/prompt-templates/{name}?scope=&cwd=`
pub async fn delete_prompt_template(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    delete_prompt_resource(&state, &name, &query, "template").await
}
// ---------------------------------------------------------------- 附件（§5.7）与日志尾部

/// 附件大小上限（10 MiB）。
pub const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
/// 附件 mime 白名单。
pub const ATTACHMENT_MIMES: [&str; 8] = [
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "text/plain",
    "text/markdown",
    "application/json",
    "application/pdf",
];

/// `POST /api/sessions/{id}/attachments?name=&mime=`：上传附件（原始字节体）。
///
/// 偏差记录：计划写 `multipart/form-data`；这里用「原始字节体 + query 里的 name/mime」，
/// 避免为 multipart 引入新依赖（前端直接 `fetch(url, {body: file})` 即可）。
pub async fn upload_attachment(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    if state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .is_none()
    {
        return Err(session_not_found(&session_id));
    }
    if body.is_empty() {
        return Err(validation(vec![FieldProblem::new("file", "附件内容为空")]));
    }
    if body.len() > MAX_ATTACHMENT_BYTES {
        return Err(validation(vec![FieldProblem::new(
            "file",
            format!("附件不能超过 10 MiB（当前 {} 字节）", body.len()),
        )]));
    }
    let mime = query
        .get("mime")
        .cloned()
        .or_else(|| {
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(|text| text.split(';').next().unwrap_or("").trim().to_string())
        })
        .unwrap_or_else(|| "application/octet-stream".to_string())
        .to_ascii_lowercase();
    if !ATTACHMENT_MIMES.contains(&mime.as_str()) {
        return Err(validation(vec![FieldProblem::new(
            "mime",
            format!("不支持的附件类型: {mime}（允许图片 / 文本 / JSON / PDF）"),
        )]));
    }
    let name = query
        .get("name")
        .map(|name| sanitize_attachment_name(name))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "file".to_string());

    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(&body);
    let sha256 = hex::encode(hasher.finalize());
    let file_path = state.paths.files_dir.join(&sha256);
    if !file_path.exists() {
        if let Err(error) = std::fs::create_dir_all(&state.paths.files_dir) {
            return Err(HttpError::new(
                ErrorCode::HomeNotWritable,
                format!("创建附件目录失败: {error}"),
            ));
        }
        let temp = state.paths.files_dir.join(format!("{sha256}.tmp"));
        if let Err(error) =
            std::fs::write(&temp, &body).and_then(|_| std::fs::rename(&temp, &file_path))
        {
            let _ = std::fs::remove_file(&temp);
            return Err(HttpError::new(
                ErrorCode::HomeNotWritable,
                format!("写入附件失败: {error}"),
            ));
        }
    }
    let row = state
        .store
        .insert_attachment(wc_store::NewAttachment {
            id: wc_core::ids::new_id("att"),
            session_id,
            sha256: sha256.clone(),
            bytes: body.len() as i64,
            mime: mime.clone(),
            name: name.clone(),
        })
        .await
        .map_err(HttpError::from)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "attachment_id": row.id,
            "sha256": sha256,
            "bytes": row.bytes,
            "mime": mime,
            "name": name,
        })),
    ))
}

fn sanitize_attachment_name(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>();
    base.chars().take(120).collect()
}

/// `GET /api/sessions/{id}/attachments`：列出会话的附件。
pub async fn list_attachments(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    if state
        .store
        .get_session(&session_id)
        .await
        .map_err(HttpError::from)?
        .is_none()
    {
        return Err(session_not_found(&session_id));
    }
    let rows = state
        .store
        .list_attachments(&session_id)
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({ "attachments": rows })))
}

/// `GET /api/logs?tail=200`：日志尾部（已脱敏；需登录模式下仅已登录用户可访问）。
pub async fn tail_logs(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let tail = query
        .get("tail")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(200)
        .clamp(1, 2000);
    let path = state.paths.logs_dir.join("wind-chalk.log");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(tail);
    let tail_lines: Vec<String> = lines[start..]
        .iter()
        .map(|line| wc_core::redact::scrub_secrets(line))
        .collect();
    Ok(Json(json!({
        "path": path.to_string_lossy(),
        "total_lines": lines.len(),
        "lines": tail_lines,
    })))
}

// ---------------------------------------------------------------- CLI-tool / MCP / 工具列表 / 通道检索（M6）

/// `GET /api/cli-tools?cwd=`：列出 CLI-tool 配置（全局 + 项目级；项目级未信任时 active=false）。
pub async fn list_cli_tools(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let cwd = prompts_cwd(query.get("cwd").map(String::as_str), None)?;
    let (entries, warnings) = crate::cli_tools::list(&state.paths, cwd.as_deref());
    Ok(Json(json!({ "tools": entries, "warnings": warnings })))
}

/// `POST /api/cli-tools` 的请求体。
#[derive(Debug, Deserialize)]
pub struct SaveCliToolBody {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub risk: Option<String>,
    #[serde(default)]
    pub params: Option<Value>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

/// `POST /api/cli-tools`：写入 cli-tools.json（全局或项目级）。
pub async fn save_cli_tool(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SaveCliToolBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let scope = body.scope.as_deref().unwrap_or("global");
    let cwd = prompts_cwd(body.cwd.as_deref(), None)?;
    let spec = wc_tools::CliToolSpec {
        name: body.name.trim().to_string(),
        command: body.command.trim().to_string(),
        args: body.args,
        description: body.description,
        risk: body.risk,
        params: body.params,
        enabled: Some(true),
    };
    let path =
        crate::cli_tools::save(&state.paths, cwd.as_deref(), scope, spec).map_err(|message| {
            validation(vec![FieldProblem::new(
                if message.contains("command") {
                    "command"
                } else {
                    "name"
                },
                message,
            )])
        })?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "saved": true, "path": path.to_string_lossy() })),
    ))
}

/// `DELETE /api/cli-tools/{name}?scope=&cwd=`
pub async fn delete_cli_tool(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let scope = query.get("scope").map(String::as_str).unwrap_or("global");
    let cwd = prompts_cwd(query.get("cwd").map(String::as_str), None)?;
    let removed = crate::cli_tools::delete(&state.paths, cwd.as_deref(), scope, &name)
        .map_err(|message| HttpError::new(ErrorCode::Validation, message))?;
    if !removed {
        return Err(HttpError::new(
            ErrorCode::NotFound,
            format!("CLI-tool 不存在: {name}"),
        ));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// `GET /api/mcp-servers?cwd=`：列出 MCP 配置（本批只展示，不启动 server）。
pub async fn list_mcp_servers(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let cwd = prompts_cwd(
        query.get("cwd").map(String::as_str),
        query.get("session_id").map(String::as_str),
    )?;
    let (entries, warnings) = crate::cli_tools::mcp_servers(&state.paths, cwd.as_deref());
    let probe = query
        .get("probe")
        .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes"));
    let mut servers: Vec<Value> = Vec::new();
    for entry in entries {
        let mut value = serde_json::to_value(&entry).unwrap_or_else(|_| json!({}));
        if probe && entry.active && entry.enabled {
            let config = wc_tools::McpServerConfig {
                name: entry.name.clone(),
                command: entry.command.clone(),
                args: entry.args.clone(),
                env: Default::default(),
                url: entry.url.clone(),
                transport: Some(entry.transport.clone()),
                headers: entry.headers.clone(),
                risk: Some(entry.risk.clone()),
                enabled: Some(true),
            };
            match wc_tools::McpClient::connect(&config, wc_tools::mcp::DEFAULT_CONNECT_TIMEOUT)
                .await
            {
                Ok(client) => {
                    let names: Vec<String> = client
                        .tools()
                        .into_iter()
                        .map(|tool| wc_tools::tool_name_for(&entry.name, &tool.name))
                        .collect();
                    value["tools"] = json!(names);
                    value["probe_error"] = Value::Null;
                }
                Err(error) => {
                    value["tools"] = json!([]);
                    value["probe_error"] = json!(error);
                }
            }
        }
        servers.push(value);
    }
    Ok(Json(json!({
        "servers": servers,
        "warnings": warnings,
        "probed": probe,
        "started": false,
        "note": "列出配置不会连接 server；probe=true 会临时连接（stdio 进程 / 远程 HTTP·SSE）并列出工具名；运行时由 spawn_run 连接生效的 server 并注册 mcp__<server>__<tool>"
    })))
}

/// `GET /api/tools?cwd=`：内置工具 + 生效的 CLI-tool（含风险档）。
pub async fn list_tools(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let cwd = prompts_cwd(
        query.get("cwd").map(String::as_str),
        query.get("session_id").map(String::as_str),
    )?;
    let settings = settings_map(&state).await?;
    let ceiling = settings
        .get("tools.allow_risk")
        .and_then(|value| value.as_str())
        .and_then(RiskLevel::parse)
        .unwrap_or(RiskLevel::Medium);
    let registry = ToolRegistry::builtin_with_ceiling(ceiling);
    let disabled = parse_disabled_tools(
        settings
            .get("tools.disabled")
            .and_then(|value| value.as_str())
            .unwrap_or("[]"),
    );
    let policies = wc_tools::parse_tool_policies_strict(
        settings
            .get("tools.policies")
            .and_then(|value| value.as_str())
            .unwrap_or("{}"),
    )
    .unwrap_or_default();
    let approval_of = |name: &str| {
        policies
            .get(name)
            .map(|policy| policy.approval.as_str().to_string())
            .unwrap_or_else(|| "inherit".to_string())
    };
    let policy_risk_of = |name: &str| {
        policies
            .get(name)
            .and_then(|policy| policy.risk)
            .map(|risk| risk.as_str().to_string())
    };
    let builtin: Vec<Value> = registry
        .spec_tuples()
        .into_iter()
        .map(|(name, description, _)| {
            let declared = registry.risk_of(&name);
            let effective = policy_risk_of(&name)
                .as_deref()
                .and_then(RiskLevel::parse)
                .or(declared);
            json!({
                "name": name,
                "description": description,
                "risk": declared.map(|risk| risk.as_str()),
                "effective_risk": effective.map(|risk| risk.as_str()),
                "approval": approval_of(&name),
                "policy_risk": policy_risk_of(&name),
                "enabled": !disabled.contains(&name),
            })
        })
        .collect();
    let (mut cli, mut warnings) = crate::cli_tools::list(&state.paths, cwd.as_deref());
    for entry in &mut cli {
        entry.enabled = entry.enabled && entry.active && !disabled.contains(&entry.name);
    }
    let cli: Vec<Value> = cli
        .into_iter()
        .map(|entry| {
            let mut value = serde_json::to_value(&entry).unwrap_or_else(|_| json!({}));
            value["approval"] = json!(approval_of(&entry.name));
            value["policy_risk"] = json!(policy_risk_of(&entry.name));
            value["effective_risk"] =
                json!(policy_risk_of(&entry.name).unwrap_or(entry.risk.clone()));
            value
        })
        .collect();
    let (custom, custom_warnings) = crate::custom_tools::list(&state.paths, cwd.as_deref());
    warnings.extend(custom_warnings);
    let custom: Vec<Value> = custom
        .into_iter()
        .map(|entry| {
            let mut value = serde_json::to_value(&entry).unwrap_or_else(|_| json!({}));
            value["approval"] = json!(approval_of(&entry.name));
            value["policy_risk"] = json!(policy_risk_of(&entry.name));
            value["effective_risk"] =
                json!(policy_risk_of(&entry.name).unwrap_or(entry.risk.clone()));
            value["registered"] = json!(
                entry.active
                    && entry.enabled
                    && entry.script_missing != Some(true)
                    && !disabled.contains(&entry.name)
            );
            value
        })
        .collect();
    Ok(Json(json!({
        "builtin": builtin,
        "cli_tools": cli,
        "custom_tools": custom,
        "disabled": disabled,
        "policies": policies,
        "warnings": warnings,
        "allow_risk": ceiling.as_str(),
    })))
}

/// `GET /api/channel/search?q=&session_id=&limit=`：通道消息摘要全文检索（LIKE）。
pub async fn search_channel(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let Some(text) = query
        .get("q")
        .map(|text| text.trim())
        .filter(|text| !text.is_empty())
    else {
        return Err(validation(vec![FieldProblem::new("q", "q 不能为空")]));
    };
    let limit = query
        .get("limit")
        .and_then(|value| value.parse().ok())
        .unwrap_or(50);
    let session = query.get("session_id").map(String::as_str);
    let messages = state
        .store
        .search_channel(text, session, limit)
        .await
        .map_err(|error| HttpError(error.to_api()))?;
    Ok(Json(json!({ "messages": messages, "query": text })))
}

// ---------------------------------------------------------------- 会话级角色覆盖 / 模型目录 / 手动压缩 / 工具开关 / 附件原件（M7 补齐）

/// `GET /api/sessions/{id}/roles`：会话级角色覆盖列表。
pub async fn get_session_roles(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let _ = resolve_session(&state, &session_id).await?;
    let overrides = state
        .store
        .list_session_roles(&session_id)
        .await
        .map_err(HttpError::from)?;
    let items: Vec<Value> = overrides
        .into_iter()
        .map(|(role, profile)| json!({ "role": role, "profile": profile }))
        .collect();
    Ok(Json(
        json!({ "session_id": session_id, "overrides": items }),
    ))
}

/// 一条会话级角色覆盖（`profile: null` 表示清除该角色的覆盖）。
#[derive(Debug, Deserialize)]
pub struct SessionRoleItem {
    pub role: String,
    #[serde(default)]
    pub profile: Option<String>,
}

/// `PUT /api/sessions/{id}/roles` 的请求体。
#[derive(Debug, Deserialize)]
pub struct SessionRolesBody {
    pub bindings: Vec<SessionRoleItem>,
}

/// `PUT /api/sessions/{id}/roles`：设置/清除会话级角色覆盖（只影响这个会话）。
pub async fn put_session_roles(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<SessionRolesBody>,
) -> Result<Json<Value>, HttpError> {
    let _ = resolve_session(&state, &session_id).await?;
    let profiles = state.store.list_profiles().await.map_err(HttpError::from)?;
    let mut problems = Vec::new();
    for item in &body.bindings {
        if Role::parse(item.role.trim()).is_none() {
            problems.push(FieldProblem::new(
                "role",
                format!("未知角色: {}", item.role),
            ));
            continue;
        }
        if let Some(profile_name) = item
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            match profiles.iter().find(|profile| profile.name == profile_name) {
                None => problems.push(FieldProblem::new(
                    "profile",
                    format!("profile 不存在: {profile_name}"),
                )),
                Some(profile) if !profile.enabled => problems.push(FieldProblem::new(
                    "profile",
                    format!("profile 已停用: {profile_name}"),
                )),
                Some(_) => {}
            }
        }
    }
    if !problems.is_empty() {
        return Err(validation(problems));
    }
    for item in &body.bindings {
        let Some(role) = Role::parse(item.role.trim()) else {
            continue;
        };
        let profile = item
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        state
            .store
            .set_session_role(&session_id, role.as_str(), profile)
            .await
            .map_err(HttpError::from)?;
    }
    get_session_roles(State(state), Path(session_id)).await
}

/// `GET /api/catalog/models`：内置模型目录（窗口/能力/价格），供设置页下拉选择。
pub async fn catalog_models(State(_state): State<Arc<AppState>>) -> Json<Value> {
    let models: Vec<Value> = wc_llm::catalog::entries()
        .iter()
        .map(|entry| {
            json!({
                "id": entry.id,
                "aliases": entry.aliases,
                "context_window": entry.context_window,
                "max_output": entry.max_output,
                "tools": entry.tools,
                "json_schema": entry.json_schema,
                "vision": entry.vision,
                "thinking": entry.thinking,
                "cache": entry.cache,
                "price": entry.price.map(|price| json!({
                    "input_per_million": price.input_per_million,
                    "output_per_million": price.output_per_million,
                    "cache_read_per_million": price.cache_read_per_million,
                })),
            })
        })
        .collect();
    Json(json!({
        "catalog_version": wc_llm::catalog::CATALOG_VERSION,
        "default_context_window": wc_llm::catalog::default_context_window(),
        "models": models,
    }))
}

/// `POST /api/sessions/{id}/compact`：手动触发一次上下文压缩（调试图标；不修改已落库消息）。
pub async fn manual_compact(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    let runtime = load_runtime(&state, Some(&session_id)).await?;
    if !runtime.is_explicitly_bound(Role::Compactor) {
        return Err(validation(vec![FieldProblem::new(
            "role",
            "未绑定 compactor 角色，无法手动压缩",
        )]));
    }
    let settings = settings_map(&state).await?;
    let config = wc_agent::context::CompactionConfig::from_lookup(|key| settings.get(key).cloned());
    let context_window = runtime
        .executor_profile()
        .and_then(|profile| profile.context_window.or(profile.model_max_context))
        .map(|window| window as usize)
        .unwrap_or(wc_llm::catalog::default_context_window() as usize);
    let records = state
        .store
        .history(&session_id, 500)
        .await
        .map_err(HttpError::from)?;
    let messages: Vec<wc_llm::ChatMessage> = records
        .iter()
        .map(|row| {
            let role = wc_llm::Role::parse(&row.role).unwrap_or(wc_llm::Role::User);
            MessageContent::from_json(&row.content_json).to_chat_message(role)
        })
        .collect();
    let count = messages.len();
    let (outcome, stats) =
        wc_agent::force_compact(&runtime, &config, context_window, messages).await;
    // 记用量与压缩行（与自动压缩同一张表，可在 /api/sessions/{id}/compactions 看到）。
    for stat in &stats {
        let priced = wc_llm::catalog::estimate_cost(&stat.model, &stat.usage);
        let _ = state
            .store
            .record_usage(wc_store::UsageRecord {
                session_id: Some(session_id.clone()),
                run_id: Some(format!("manual-compact-{}", wc_core::clock::now_ms())),
                role: stat.role.as_str().to_string(),
                model: Some(stat.model.clone()),
                input_tokens: stat.usage.input as i64,
                output_tokens: stat.usage.output as i64,
                cache_read_tokens: stat.usage.cache_read as i64,
                cost_usd: priced.map(|(cost, _)| cost),
                price_version: priced.map(|(_, version)| version.to_string()),
                status: if stat.degraded() { "fallback" } else { "ok" }.to_string(),
                is_local: stat.is_local,
                profile_id: None,
            })
            .await;
    }
    let status = match outcome.status {
        wc_agent::CompactionStatus::Done => "done",
        wc_agent::CompactionStatus::Skipped => "skipped",
    };
    let _ = state
        .store
        .record_compaction(wc_store::NewCompaction {
            session_id: session_id.clone(),
            run_id: None,
            manager: "execution".to_string(),
            threshold: outcome.threshold as i64,
            tokens_before: Some(outcome.tokens_before as i64),
            tokens_after: Some(outcome.tokens_after as i64),
            messages_before: Some(outcome.messages_before as i64),
            messages_after: Some(outcome.messages_after as i64),
            status: status.to_string(),
            reason: outcome.reason.clone(),
        })
        .await;
    Ok(Json(json!({
        "session_id": session_id,
        "workdir": session.cwd,
        "manager": "execution",
        "status": status,
        "reason": outcome.reason,
        "threshold": outcome.threshold,
        "tokens_before": outcome.tokens_before,
        "tokens_after": outcome.tokens_after,
        "messages_in": count,
        "messages_before": outcome.messages_before,
        "messages_after": outcome.messages_after,
        "chunks": outcome.chunks,
        "degraded": outcome.degraded,
        "summary_preview": outcome.summary.chars().take(400).collect::<String>(),
        "calls": stats.len(),
    })))
}

/// `PATCH /api/tools/{name}` 的请求体（字段都可选：只改传了的）。
#[derive(Debug, Deserialize)]
pub struct PatchToolBody {
    /// 启用/禁用（写入 `tools.disabled`）。
    #[serde(default)]
    pub enabled: Option<bool>,
    /// 审批等级：`inherit` / `require` / `allow`（写入 `tools.policies`）。
    #[serde(default)]
    pub approval: Option<String>,
    /// 风险档覆盖：`low|medium|high|critical`；`null` 清除覆盖。
    #[serde(default, deserialize_with = "optional_nullable")]
    pub risk: Option<Option<String>>,
}

/// `PATCH /api/tools/{name}`：工具卡片的开关 / 审批等级 / 风险档覆盖。
pub async fn patch_tool(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(body): Json<PatchToolBody>,
) -> Result<Json<Value>, HttpError> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "name",
            "工具名不能为空",
        )]));
    }
    let settings = settings_map(&state).await?;
    let mut disabled = parse_disabled_tools(
        settings
            .get("tools.disabled")
            .and_then(|value| value.as_str())
            .unwrap_or("[]"),
    );
    let mut policies = wc_tools::parse_tool_policies_strict(
        settings
            .get("tools.policies")
            .and_then(|value| value.as_str())
            .unwrap_or("{}"),
    )
    .unwrap_or_default();
    let mut patch: Vec<(String, Value)> = Vec::new();
    if let Some(enabled) = body.enabled {
        if enabled {
            disabled.retain(|item| item != &name);
        } else if !disabled.contains(&name) {
            disabled.push(name.clone());
        }
        let text = serde_json::to_string(&disabled).unwrap_or_else(|_| "[]".to_string());
        patch.push(("tools.disabled".to_string(), json!(text)));
    }
    let mut policy_changed = false;
    let mut policy = policies.get(&name).copied().unwrap_or_default();
    if let Some(approval_text) = body.approval.as_deref() {
        let Some(mode) = wc_tools::ApprovalMode::parse(approval_text) else {
            return Err(validation(vec![FieldProblem::new(
                "approval",
                "approval 只能是 inherit / require / allow",
            )]));
        };
        policy.approval = mode;
        policy_changed = true;
    }
    if let Some(risk_value) = &body.risk {
        match risk_value {
            None => policy.risk = None,
            Some(text) => {
                let Some(risk) = RiskLevel::parse(text) else {
                    return Err(validation(vec![FieldProblem::new(
                        "risk",
                        "risk 只能是 low / medium / high / critical 或 null",
                    )]));
                };
                policy.risk = Some(risk);
            }
        }
        policy_changed = true;
    }
    if policy_changed {
        if policy.approval == wc_tools::ApprovalMode::Inherit && policy.risk.is_none() {
            policies.remove(&name);
        } else {
            policies.insert(name.clone(), policy);
        }
        let text = serde_json::to_string(&policies).unwrap_or_else(|_| "{}".to_string());
        patch.push(("tools.policies".to_string(), json!(text)));
    }
    if !patch.is_empty() {
        state
            .store
            .set_settings(patch)
            .await
            .map_err(HttpError::from)?;
    }
    Ok(Json(json!({
        "name": name,
        "enabled": !disabled.contains(&name),
        "disabled": disabled,
        "approval": policies
            .get(&name)
            .map(|policy| policy.approval.as_str().to_string())
            .unwrap_or_else(|| "inherit".to_string()),
        "policy_risk": policies
            .get(&name)
            .and_then(|policy| policy.risk)
            .map(|risk| risk.as_str().to_string()),
    })))
}

/// `GET /api/attachments/{id}/raw`：读附件原件（带 mime 与 inline 文件名）。
pub async fn attachment_raw(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Response, HttpError> {
    let row = state
        .store
        .get_attachment(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, format!("附件不存在: {id}")))?;
    let bytes = std::fs::read(state.paths.files_dir.join(&row.sha256))
        .map_err(|_| HttpError::new(ErrorCode::NotFound, format!("附件文件缺失: {id}")))?;
    let mut response = (StatusCode::OK, bytes).into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&row.mime) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    let ascii_name: String = row
        .name
        .chars()
        .map(|ch| {
            if ch.is_ascii_graphic() && ch != '"' && ch != '\\' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let filename = if ascii_name.trim_matches('_').is_empty() {
        "attachment".to_string()
    } else {
        ascii_name
    };
    if let Ok(value) = HeaderValue::from_str(&format!("inline; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

// ---------------------------------------------------------------- 本地路径浏览 / CLI-tool 自动探测（工具页辅助）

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

/// `GET /api/fs/list?path=`：列出本地目录（供「选择工具路径」弹窗用；不传 `path` 时列主目录）。
pub async fn list_fs(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let raw = query
        .get("path")
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty());
    let requested = match raw {
        Some(text) => PathBuf::from(text),
        None => state.paths.home.clone(),
    };
    let dir = std::fs::canonicalize(&requested).map_err(|_| {
        validation(vec![FieldProblem::new(
            "path",
            format!("目录不存在: {}", requested.display()),
        )])
    })?;
    if !dir.is_dir() {
        return Err(validation(vec![FieldProblem::new("path", "不是目录")]));
    }
    let mut entries: Vec<Value> = Vec::new();
    if let Ok(read) = std::fs::read_dir(&dir) {
        for entry in read.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let is_dir = meta.is_dir();
            let executable = !is_dir && is_executable_file(&path);
            entries.push(json!({
                "name": name,
                "path": path.to_string_lossy(),
                "is_dir": is_dir,
                "executable": executable,
                "size": if is_dir { 0 } else { meta.len() },
            }));
        }
    }
    entries.sort_by(|a, b| {
        let a_dir = a["is_dir"].as_bool().unwrap_or(false);
        let b_dir = b["is_dir"].as_bool().unwrap_or(false);
        b_dir.cmp(&a_dir).then_with(|| {
            a["name"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&b["name"].as_str().unwrap_or("").to_lowercase())
        })
    });
    Ok(Json(json!({
        "path": dir.to_string_lossy(),
        "parent": dir.parent().map(|parent| parent.to_string_lossy().to_string()),
        "entries": entries,
    })))
}

#[cfg(windows)]
fn is_executable_file(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "exe" | "bat" | "cmd" | "com" | "ps1"
            )
        })
        .unwrap_or(false)
}

#[cfg(unix)]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// `POST /api/cli-tools/probe` 的请求体。
#[derive(Debug, Deserialize)]
pub struct ProbeCliBody {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

/// `POST /api/cli-tools/probe`：跑 `<command> --help`/`-h`（含子命令与“输出后挂起”进程处理），
/// 自动生成名字 / 描述 / 参数模板（`{{参数}}`）/ 参数 schema / 风险档建议 / 子命令列表。
pub async fn probe_cli_tool(Json(body): Json<ProbeCliBody>) -> Result<Json<Value>, HttpError> {
    let command = body.command.trim().to_string();
    if command.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "command",
            "command 不能为空",
        )]));
    }
    crate::cli_probe::probe(&command, &body.args)
        .await
        .map(Json)
        .map_err(|message| validation(vec![FieldProblem::new("command", message)]))
}

// ---------------------------------------------------------------- 系统原生路径对话框 / 数据库路径迁移

/// `POST /api/fs/pick` 的请求体。
#[derive(Debug, Deserialize)]
pub struct PickPathBody {
    /// `dir` / `file` / `save`。
    pub kind: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub default_name: Option<String>,
}

/// `POST /api/fs/pick`：在服务端所在机器上弹出系统原生对话框，返回选中的路径（取消返回 `cancelled: true`）。
pub async fn pick_path(Json(body): Json<PickPathBody>) -> Result<Json<Value>, HttpError> {
    let Some(kind) = crate::pick::PickKind::parse(&body.kind) else {
        return Err(validation(vec![FieldProblem::new(
            "kind",
            "kind 只能是 dir / file / save",
        )]));
    };
    match crate::pick::pick_with_os_dialog(
        kind,
        body.title.as_deref(),
        body.default_name.as_deref(),
    )
    .await
    {
        Ok(Some(path)) => Ok(Json(json!({ "path": path, "cancelled": false }))),
        Ok(None) => Ok(Json(json!({ "path": null, "cancelled": true }))),
        Err(message) => Err(HttpError(ApiError::new(ErrorCode::Validation, message))),
    }
}

/// `POST /api/db/migrate` 的请求体。
#[derive(Debug, Deserialize)]
pub struct MigrateDbBody {
    pub path: String,
}

/// `POST /api/db/migrate`：把当前 SQLite 库一致性快照复制到新路径，并把 `db_path` 写入 `config.json`（重启服务后生效）。
pub async fn migrate_db(
    State(state): State<Arc<AppState>>,
    Json(body): Json<MigrateDbBody>,
) -> Result<Json<Value>, HttpError> {
    let raw = body.path.trim();
    if raw.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "path",
            "新数据库路径不能为空",
        )]));
    }
    let target = PathBuf::from(raw);
    if !target.is_absolute() {
        return Err(validation(vec![FieldProblem::new(
            "path",
            "新数据库路径必须是绝对路径",
        )]));
    }
    if target == state.paths.db_file {
        return Err(validation(vec![FieldProblem::new(
            "path",
            "新路径与当前数据库相同",
        )]));
    }
    if target.exists() {
        return Err(validation(vec![FieldProblem::new(
            "path",
            "目标文件已存在，请换一个文件名（不会覆盖已有文件）",
        )]));
    }
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            HttpError(ApiError::new(
                ErrorCode::Internal,
                format!("无法创建目标目录 {}: {error}", parent.display()),
            ))
        })?;
    }
    let target_text = target.to_string_lossy().to_string();
    state
        .store
        .db()
        .vacuum_into(&target_text)
        .await
        .map_err(|error| {
            HttpError(ApiError::new(
                ErrorCode::Internal,
                format!("迁移数据库失败: {error}"),
            ))
        })?;
    // 校验副本是合法 SQLite 文件
    let valid = std::fs::read(&target)
        .map(|bytes| bytes.len() >= 16 && &bytes[..15] == b"SQLite format 3")
        .unwrap_or(false);
    if !valid {
        let _ = std::fs::remove_file(&target);
        return Err(HttpError(ApiError::new(
            ErrorCode::Internal,
            "迁移产物不是有效的 SQLite 文件，已清理",
        )));
    }
    // 更新 config.json 的 db_path（保留其它字段，原子写入）
    let config_path = &state.paths.config_file;
    let mut config: Value = match std::fs::read_to_string(config_path) {
        Ok(text) => serde_json::from_str(&text).map_err(|error| {
            HttpError(ApiError::new(
                ErrorCode::Internal,
                format!("config.json 不是合法 JSON，无法写入 db_path: {error}"),
            ))
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => {
            return Err(HttpError(ApiError::new(
                ErrorCode::Internal,
                format!("无法读取 config.json: {error}"),
            )));
        }
    };
    if !config.is_object() {
        config = json!({});
    }
    config["db_path"] = json!(target_text);
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            HttpError(ApiError::new(
                ErrorCode::Internal,
                format!("无法创建配置目录: {error}"),
            ))
        })?;
    }
    let pretty = serde_json::to_string_pretty(&config)
        .map_err(|error| HttpError(ApiError::new(ErrorCode::Internal, error.to_string())))?;
    let tmp_path = config_path.with_extension("json.tmp");
    std::fs::write(&tmp_path, format!("{pretty}\n")).map_err(|error| {
        HttpError(ApiError::new(
            ErrorCode::Internal,
            format!("无法写入 config.json: {error}"),
        ))
    })?;
    std::fs::rename(&tmp_path, config_path).map_err(|error| {
        HttpError(ApiError::new(
            ErrorCode::Internal,
            format!("无法替换 config.json: {error}"),
        ))
    })?;
    let bytes = std::fs::metadata(&target)
        .map(|meta| meta.len())
        .unwrap_or(0);
    Ok(Json(json!({
        "path": target_text,
        "bytes": bytes,
        "current_db": state.paths.db_file.to_string_lossy(),
        "config_updated": true,
        "config_file": config_path.to_string_lossy(),
        "restart_required": true,
        "note": "已复制当前数据库快照并写入 config.json 的 db_path；重启服务后生效（若启动时用了 --db 或 WIND_CHALK_DB，它们优先于 config.json）",
    })))
}

// ---------------------------------------------------------------- 任务白板 / 多智能体监测

/// `GET /api/sessions/{id}/board`：任务白板 + 关键情报 + 多智能体监测（活跃运行 / 角色绑定 / 已启用工具列表）。
pub async fn get_board(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    let tasks = state
        .store
        .list_board_tasks(&session.id)
        .await
        .map_err(HttpError::from)?;
    let findings = state
        .store
        .list_board_findings(&session.id)
        .await
        .map_err(HttpError::from)?;
    let run = match session.active_run_id.as_deref() {
        Some(run_id) => state.store.get_run(run_id).await.ok().flatten().map(|row| {
            json!({
                "id": row.id,
                "status": row.status,
                "goal": row.goal,
                "error": row.error,
                "started_at": row.started_at,
                "spent_tokens": row.spent_tokens,
                "spent_turns": row.spent_turns,
            })
        }),
        None => None,
    };

    // 已启用工具列表（执行器可见的内置 + CLI 工具；已剔除被禁用项）
    let settings = settings_map(&state).await?;
    let ceiling = settings
        .get("tools.allow_risk")
        .and_then(|value| value.as_str())
        .and_then(RiskLevel::parse)
        .unwrap_or(RiskLevel::Medium);
    let disabled = parse_disabled_tools(
        settings
            .get("tools.disabled")
            .and_then(|value| value.as_str())
            .unwrap_or("[]"),
    );
    let registry = ToolRegistry::builtin_with_ceiling(ceiling);
    let mut tools: Vec<Value> = registry
        .spec_tuples()
        .into_iter()
        .filter(|(name, _, _)| !disabled.contains(name))
        .map(|(name, description, _)| {
            json!({
                "name": name,
                "description": description,
                "source": "builtin",
                "risk": registry.risk_of(&name).map(|risk| risk.as_str()),
            })
        })
        .collect();
    let cwd = session.cwd.clone();
    let (cli_tools, _) =
        crate::cli_tools::list(&state.paths, cwd.as_deref().map(std::path::Path::new));
    for entry in cli_tools {
        if entry.active && entry.enabled && !disabled.contains(&entry.name) {
            tools.push(json!({
                "name": entry.name,
                "description": entry.description,
                "source": "cli",
                "risk": entry.risk,
                "command": entry.command,
                "args": entry.args,
                "params": entry.params,
            }));
        }
    }
    let (custom_tools, _) =
        crate::custom_tools::list(&state.paths, cwd.as_deref().map(std::path::Path::new));
    for entry in custom_tools {
        if entry.active
            && entry.enabled
            && entry.script_missing != Some(true)
            && !disabled.contains(&entry.name)
        {
            tools.push(json!({
                "name": entry.name,
                "description": entry.description,
                "source": if entry.kind == "http" { "http" } else { "script" },
                "risk": entry.risk,
                "method": entry.method,
                "url": entry.url,
                "headers": entry.headers,
                "body": entry.body,
                "runtime": entry.runtime,
                "file": entry.file,
                "params": entry.params,
            }));
        }
    }

    // 多智能体监测：每个角色的绑定链 + 任务分配/进行中/待验收统计
    let bindings = state
        .store
        .list_role_bindings()
        .await
        .map_err(HttpError::from)?;
    let profiles = state.store.list_profiles().await.map_err(HttpError::from)?;
    let active = state
        .store
        .active_profile_name()
        .await
        .map_err(HttpError::from)?;
    let available: Vec<String> = profiles
        .iter()
        .filter(|profile| profile.enabled)
        .map(|profile| profile.name.clone())
        .collect();
    let mut agents = Vec::new();
    for role in Role::ALL {
        let role = *role;
        let chain = wc_core::roles::resolve_chain(role, &bindings, active.as_deref(), &available);
        let role_name = role.as_str();
        let assigned: Vec<&wc_store::BoardTask> = tasks
            .iter()
            .filter(|task| task.owner.as_deref() == Some(role_name))
            .collect();
        let in_progress: Vec<&wc_store::BoardTask> = assigned
            .iter()
            .copied()
            .filter(|task| task.status == "in_progress" || task.status == "dispatched")
            .collect();
        let review: Vec<&wc_store::BoardTask> = assigned
            .iter()
            .copied()
            .filter(|task| task.status == "review")
            .collect();
        let done = assigned.iter().filter(|task| task.status == "done").count();
        let failed = assigned
            .iter()
            .filter(|task| task.status == "failed" || task.status == "rejected")
            .count();
        let current_task = in_progress
            .first()
            .or_else(|| review.first())
            .map(|task| json!({"id": task.id, "title": task.title, "status": task.status}));
        let status = if run.is_some()
            && (role == Role::Planner
                || (role == Role::Executor && !in_progress.is_empty())
                || (role == Role::Judge && !review.is_empty()))
        {
            "active"
        } else if current_task.is_some() {
            "assigned"
        } else {
            "idle"
        };
        agents.push(json!({
            "role": role_name,
            "chain": chain.targets.iter().map(|target| target.profile.clone()).collect::<Vec<_>>(),
            "missing": chain.missing,
            "bound": !chain.targets.is_empty(),
            "status": status,
            "tasks": {
                "assigned": assigned.len(),
                "in_progress": in_progress.len(),
                "review": review.len(),
                "done": done,
                "failed": failed,
            },
            "current_task": current_task,
            "tools": tools.iter().map(|tool| tool["name"].clone()).collect::<Vec<_>>(),
        }));
    }

    let mut stats = serde_json::Map::new();
    for status in wc_agent::TASK_STATUSES {
        let count = tasks.iter().filter(|task| task.status == *status).count();
        stats.insert((*status).to_string(), json!(count));
    }
    stats.insert("total".to_string(), json!(tasks.len()));

    Ok(Json(json!({
        "session": {
            "id": session.id,
            "title": session.title,
            "cwd": session.cwd,
            "status": session.status,
        },
        "run": run,
        "tasks": tasks,
        "findings": findings,
        "subagents": state
            .store
            .list_subagents(&session.id)
            .await
            .map_err(HttpError::from)?,
        "agents": agents,
        "tools": tools,
        "stats": stats,
    })))
}

/// `POST /api/sessions/{id}/tasks`：人工向任务白板添加任务（待下发）。
#[derive(Debug, Deserialize)]
pub struct CreateTaskBody {
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub acceptance: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub priority: Option<i64>,
}

pub async fn create_board_task(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<CreateTaskBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    let title = body.title.trim();
    if title.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "title",
            "任务标题不能为空",
        )]));
    }
    let task = state
        .store
        .create_board_task(wc_store::NewBoardTask {
            session_id: session.id,
            run_id: session.active_run_id.clone(),
            plan_node_key: None,
            title: title.to_string(),
            description: body
                .description
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty()),
            acceptance: body
                .acceptance
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty()),
            status: Some("pending".to_string()),
            owner: body
                .owner
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty()),
            priority: body.priority.unwrap_or(0),
            created_by: Some("user".to_string()),
        })
        .await
        .map_err(HttpError::from)?;
    Ok((StatusCode::CREATED, Json(json!({ "task": task }))))
}

/// `PATCH /api/tasks/{id}`：任务下发 / 状态更新 / 验收（done / rejected）/ 驳回说明。
#[derive(Debug, Deserialize)]
pub struct UpdateTaskBody {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub acceptance: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default)]
    pub result_summary: Option<String>,
    #[serde(default)]
    pub review_note: Option<String>,
}

pub async fn update_board_task(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<UpdateTaskBody>,
) -> Result<Json<Value>, HttpError> {
    if let Some(status) = body.status.as_deref()
        && !wc_agent::TASK_STATUSES.contains(&status)
    {
        return Err(validation(vec![FieldProblem::new(
            "status",
            "status 只能是 pending / dispatched / in_progress / review / done / rejected / failed",
        )]));
    }
    let current = state
        .store
        .get_board_task(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("任务不存在: {id}"),
            ))
        })?;
    // 验收约束：置为 done（验收通过）或 rejected（驳回）需要任务处于 review（或进行中）
    if let Some(status) = body.status.as_deref()
        && matches!(status, "done" | "rejected")
        && !matches!(
            current.status.as_str(),
            "review" | "in_progress" | "dispatched"
        )
    {
        return Err(validation(vec![FieldProblem::new(
            "status",
            format!(
                "当前任务状态为 {}，需先生成/提交验收后再验收或驳回",
                current.status
            ),
        )]));
    }
    let updated = state
        .store
        .update_board_task(
            &id,
            wc_store::BoardTaskPatch {
                title: body
                    .title
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty()),
                description: body.description,
                acceptance: body.acceptance,
                status: body.status.map(|text| text.trim().to_string()),
                owner: body.owner,
                priority: body.priority,
                result_summary: body.result_summary,
                review_note: body.review_note,
                position: None,
            },
        )
        .await
        .map_err(HttpError::from)?;
    let Some(task) = updated else {
        return Err(HttpError(ApiError::new(
            ErrorCode::NotFound,
            format!("任务不存在: {id}"),
        )));
    };
    Ok(Json(json!({ "task": task })))
}

/// `DELETE /api/tasks/{id}`：删除白板任务。
pub async fn delete_board_task(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let deleted = state
        .store
        .delete_board_task(&id)
        .await
        .map_err(HttpError::from)?;
    if !deleted {
        return Err(HttpError(ApiError::new(
            ErrorCode::NotFound,
            format!("任务不存在: {id}"),
        )));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// `POST /api/sessions/{id}/findings`：人工向关键情报共享板添加一条情报。
#[derive(Debug, Deserialize)]
pub struct CreateFindingBody {
    #[serde(default)]
    pub kind: Option<String>,
    pub content: String,
    #[serde(default)]
    pub task_id: Option<String>,
}

pub async fn create_board_finding(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Json(body): Json<CreateFindingBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let session = resolve_session(&state, &session_id).await?;
    let content = body.content.trim();
    if content.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "content",
            "情报内容不能为空",
        )]));
    }
    let finding = state
        .store
        .add_board_finding(wc_store::NewBoardFinding {
            session_id: session.id,
            run_id: session.active_run_id.clone(),
            task_id: body.task_id,
            kind: body.kind,
            content: content.to_string(),
            source: Some("user".to_string()),
        })
        .await
        .map_err(HttpError::from)?;
    Ok((StatusCode::CREATED, Json(json!({ "finding": finding }))))
}

/// `PATCH /api/findings/{id}/verification` 的请求体。
#[derive(Debug, Deserialize)]
pub struct FindingVerificationBody {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub poe_level: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub evidence_ids: Option<Vec<String>>,
    #[serde(default)]
    pub actor: Option<String>,
}

/// `PATCH /api/findings/{id}/verification`：设置 finding 的验证状态 / POE / 备注 / 证据。
pub async fn update_finding_verification(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<FindingVerificationBody>,
) -> Result<Json<Value>, HttpError> {
    let finding = state
        .store
        .get_board_finding(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "finding 不存在"))?;
    let status = body
        .status
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| finding.verification_status.clone());
    if !wc_store::FINDING_VERIFICATION_STATUSES.contains(&status.as_str()) {
        return Err(validation(vec![FieldProblem::new(
            "status",
            format!(
                "status 只能是 {}",
                wc_store::FINDING_VERIFICATION_STATUSES.join(" / ")
            ),
        )]));
    }
    let poe_level = body
        .poe_level
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| finding.poe_level.clone());
    if !wc_store::FINDING_POE_LEVELS.contains(&poe_level.as_str()) {
        return Err(validation(vec![FieldProblem::new(
            "poe_level",
            format!(
                "poe_level 只能是 {}",
                wc_store::FINDING_POE_LEVELS.join(" / ")
            ),
        )]));
    }
    let note_field = body.note.map(|note| note.trim().to_string());
    let effective_note = note_field
        .clone()
        .or_else(|| finding.verification_note.clone())
        .unwrap_or_default();
    let evidence_field = body.evidence_ids.map(|ids| {
        let mut deduped: Vec<String> = Vec::new();
        for item in ids {
            let trimmed = item.trim();
            if !trimmed.is_empty()
                && trimmed.chars().count() <= 200
                && !deduped.iter().any(|existing| existing == trimmed)
            {
                deduped.push(trimmed.to_string());
            }
            if deduped.len() >= 50 {
                break;
            }
        }
        deduped
    });
    let effective_evidence = evidence_field
        .clone()
        .unwrap_or_else(|| finding.evidence_ids.clone());
    if status == "verified" && effective_note.trim().is_empty() && effective_evidence.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "note",
            "标记 verified 需要填写验证说明或至少一个证据 id",
        )]));
    }
    let provided_note = note_field
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let provided_evidence = evidence_field.as_ref().is_some_and(|ids| !ids.is_empty());
    if status == "verified" && provided_note.is_empty() && !provided_evidence {
        return Err(validation(vec![FieldProblem::new(
            "note",
            "标记 verified 需要在本次请求里填写验证说明或至少一个证据 id",
        )]));
    }
    if status == "false_positive" && provided_note.is_empty() {
        return Err(validation(vec![FieldProblem::new(
            "note",
            "标记 false_positive 需要填写原因说明",
        )]));
    }
    let actor = body
        .actor
        .map(|actor| actor.trim().to_string())
        .filter(|actor| !actor.is_empty())
        .unwrap_or_else(|| "human".to_string());
    let actor: String = actor.chars().take(64).collect();
    let now = wc_core::clock::now_rfc3339();
    let action = match status.as_str() {
        "verified" => "verify",
        "false_positive" => "false_positive",
        "needs_retest" => "needs_retest",
        _ => "reopen",
    };
    let verified = matches!(status.as_str(), "verified" | "false_positive");
    let patch = wc_store::FindingVerificationPatch {
        verification_status: Some(status.clone()),
        poe_level: Some(poe_level.clone()),
        verification_note: note_field,
        evidence_ids: evidence_field,
        verified_by: Some(if verified {
            actor.clone()
        } else {
            String::new()
        }),
        verified_at: Some(if verified { now } else { String::new() }),
        ..Default::default()
    };
    let updated = state
        .store
        .update_finding_verification(&id, patch)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "finding 不存在"))?;
    let verification = state
        .store
        .add_finding_verification(wc_store::NewFindingVerification {
            finding_id: id,
            action: action.to_string(),
            from_status: Some(finding.verification_status),
            to_status: status,
            poe_level: Some(poe_level),
            note: (!effective_note.trim().is_empty()).then_some(effective_note),
            evidence_ids: effective_evidence,
            actor: Some(actor),
            task_id: None,
        })
        .await
        .map_err(HttpError::from)?;
    Ok(Json(
        json!({ "finding": updated, "verification": verification }),
    ))
}

/// `POST /api/findings/{id}/retest` 的请求体。
#[derive(Debug, Deserialize)]
pub struct RetestFindingBody {
    #[serde(default)]
    pub instruction: Option<String>,
}

/// `POST /api/findings/{id}/retest`：创建一条重测任务并把 finding 标为 `needs_retest`。
pub async fn retest_finding(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<RetestFindingBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let finding = state
        .store
        .get_board_finding(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "finding 不存在"))?;
    let session = resolve_session(&state, &finding.session_id).await?;
    let instruction = body
        .instruction
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let summary: String = finding
        .content
        .replace('\n', " ")
        .chars()
        .take(48)
        .collect();
    let description = format!(
        "复测以下关键情报，实际复现/复核后给出结论（verified / false_positive / needs_retest）与依据，并把 finding 验证状态更新为对应状态（附 note 或 evidence_ids）。\n- finding_id: {}\n- 类型: {}\n- 内容: {}\n- 当前状态: {}（POE {}）\n- 之前备注: {}\n- 已有证据 id: {}\n{}",
        finding.id,
        finding.kind,
        finding.content,
        finding.verification_status,
        finding.poe_level,
        finding.verification_note.as_deref().unwrap_or("（无）"),
        if finding.evidence_ids.is_empty() {
            "（无）".to_string()
        } else {
            finding.evidence_ids.join(", ")
        },
        instruction
            .as_deref()
            .map(|text| format!("额外要求：{text}\n"))
            .unwrap_or_default(),
    );
    let task = state
        .store
        .create_board_task(wc_store::NewBoardTask {
            session_id: finding.session_id.clone(),
            run_id: session.active_run_id.clone(),
            plan_node_key: None,
            title: format!("重测：{summary}"),
            description: Some(description),
            acceptance: Some(format!(
                "finding {} 的验证状态已更新（verified / false_positive / needs_retest）并写明依据",
                finding.id
            )),
            status: Some("pending".to_string()),
            owner: None,
            priority: 1,
            created_by: Some("retest".to_string()),
        })
        .await
        .map_err(HttpError::from)?;
    let now = wc_core::clock::now_rfc3339();
    let updated = state
        .store
        .update_finding_verification(
            &id,
            wc_store::FindingVerificationPatch {
                verification_status: Some("needs_retest".to_string()),
                retest_count: Some(finding.retest_count + 1),
                retest_task_id: Some(task.id.clone()),
                last_retested_at: Some(now),
                verified_by: Some(String::new()),
                verified_at: Some(String::new()),
                ..Default::default()
            },
        )
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "finding 不存在"))?;
    let verification = state
        .store
        .add_finding_verification(wc_store::NewFindingVerification {
            finding_id: id,
            action: "retest_requested".to_string(),
            from_status: Some(finding.verification_status),
            to_status: "needs_retest".to_string(),
            poe_level: Some(finding.poe_level),
            note: instruction,
            evidence_ids: finding.evidence_ids,
            actor: Some("human".to_string()),
            task_id: Some(task.id.clone()),
        })
        .await
        .map_err(HttpError::from)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "finding": updated, "task": task, "verification": verification })),
    ))
}

/// `GET /api/findings/{id}/verifications`：finding 的验证/重测历史。
pub async fn list_finding_verifications(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let finding = state
        .store
        .get_board_finding(&id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| HttpError::new(ErrorCode::NotFound, "finding 不存在"))?;
    let verifications = state
        .store
        .list_finding_verifications(&id)
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({
        "finding_id": finding.id,
        "verifications": verifications,
    })))
}
