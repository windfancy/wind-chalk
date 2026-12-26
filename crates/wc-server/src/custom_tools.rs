//! 自定义工具（HTTP / 脚本）的配置读写与注册。
//!
//! - `custom-tools.json`（全局 `<home>/custom-tools.json` + 项目 `<cwd>/.wind-chalk/custom-tools.json`，项目级需信任）。
//! - 脚本代码存放在同目录的 `scripts/<name>.<ext>`（全局 `<home>/scripts/`，项目 `<cwd>/.wind-chalk/scripts/`）。
//! - 生效的工具会注册进 `ToolRegistry`，风险档由配置声明并照常走风险上限/审批门。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use wc_core::ErrorCode;
use wc_store::Paths;
use wc_tools::{CustomToolSpec, HttpTool, ScriptTool, parse_custom_tools};

use crate::error::HttpError;
use crate::state::AppState;

const MAX_SCRIPT_BYTES: usize = 256 * 1024;

/// 列表视图的一条自定义工具。
#[derive(Debug, Clone, Serialize)]
pub struct CustomToolEntry {
    pub name: String,
    pub kind: String,
    pub description: Option<String>,
    pub risk: String,
    pub params: Option<Value>,
    pub enabled: bool,
    /// `global` / `project`
    pub source: String,
    /// 配置文件路径。
    pub path: String,
    /// 项目级未信任时为 false（不会被注册）。
    pub active: bool,
    pub trusted: bool,
    pub timeout_seconds: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_missing: Option<bool>,
}

fn global_file(paths: &Paths) -> PathBuf {
    paths.home.join("custom-tools.json")
}

fn project_file(cwd: &Path) -> PathBuf {
    cwd.join(".wind-chalk").join("custom-tools.json")
}

fn global_script_dir(paths: &Paths) -> PathBuf {
    paths.home.join("scripts")
}

fn project_script_dir(cwd: &Path) -> PathBuf {
    cwd.join(".wind-chalk").join("scripts")
}

fn script_ext(runtime: &str) -> &'static str {
    match runtime {
        "node" => "js",
        "python" | "python3" => "py",
        "powershell" | "pwsh" => "ps1",
        "bash" | "sh" => "sh",
        "cmd" => "bat",
        _ => "txt",
    }
}

fn read_specs(path: &Path) -> Result<Vec<CustomToolSpec>, String> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("读取 {} 失败: {error}", path.display()))?;
    parse_custom_tools(&text)
}

struct Collected {
    spec: CustomToolSpec,
    source: String,
    path: PathBuf,
    active: bool,
    trusted: bool,
    script_dir: PathBuf,
}

fn collect(paths: &Paths, cwd: Option<&Path>) -> (Vec<Collected>, Vec<String>) {
    let mut items: Vec<Collected> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let global_path = global_file(paths);
    match read_specs(&global_path) {
        Ok(specs) => items.extend(specs.into_iter().map(|spec| Collected {
            spec,
            source: "global".to_string(),
            path: global_path.clone(),
            active: true,
            trusted: true,
            script_dir: global_script_dir(paths),
        })),
        Err(error) => warnings.push(error),
    }
    if let Some(cwd) = cwd {
        let path = project_file(cwd);
        if path.is_file() {
            let trusted = crate::trust::is_project_trusted(paths, cwd);
            match read_specs(&path) {
                Ok(specs) => {
                    for spec in specs {
                        let item = Collected {
                            spec,
                            source: "project".to_string(),
                            path: path.clone(),
                            active: trusted,
                            trusted,
                            script_dir: project_script_dir(cwd),
                        };
                        if trusted
                            && let Some(existing) = items
                                .iter_mut()
                                .find(|entry| entry.spec.name() == item.spec.name())
                        {
                            *existing = item;
                            continue;
                        }
                        if !trusted
                            && items
                                .iter()
                                .any(|entry| entry.spec.name() == item.spec.name())
                        {
                            continue;
                        }
                        items.push(item);
                    }
                }
                Err(error) => warnings.push(error),
            }
        }
    }
    (items, warnings)
}

fn entry_from_collected(item: Collected) -> CustomToolEntry {
    let base = CustomToolEntry {
        name: item.spec.name().to_string(),
        kind: match &item.spec {
            CustomToolSpec::Http { .. } => "http".to_string(),
            CustomToolSpec::Script { .. } => "script".to_string(),
        },
        description: item.spec.description().map(str::to_string),
        risk: item.spec.risk_level().as_str().to_string(),
        params: Some(item.spec.params()),
        enabled: item.spec.is_enabled(),
        source: item.source,
        path: item.path.to_string_lossy().to_string(),
        active: item.active,
        trusted: item.trusted,
        timeout_seconds: item.spec.timeout_seconds(),
        method: None,
        url: None,
        headers: None,
        body: None,
        runtime: None,
        file: None,
        code: None,
        script_missing: None,
    };
    match item.spec {
        CustomToolSpec::Http {
            method,
            url,
            headers,
            body,
            ..
        } => CustomToolEntry {
            method: Some(method.unwrap_or_else(|| "GET".to_string())),
            url: Some(url),
            headers: Some(headers),
            body,
            ..base
        },
        CustomToolSpec::Script { runtime, file, .. } => {
            let script_path = item.script_dir.join(&file);
            let code = std::fs::read_to_string(&script_path).ok();
            CustomToolEntry {
                script_missing: Some(code.is_none()),
                runtime: Some(runtime),
                file: Some(file),
                code,
                ..base
            }
        }
    }
}

/// 列出自定义工具（全局 + 项目级，项目级未信任时 `active=false`）。
pub fn list(paths: &Paths, cwd: Option<&Path>) -> (Vec<CustomToolEntry>, Vec<String>) {
    let (items, warnings) = collect(paths, cwd);
    (
        items.into_iter().map(entry_from_collected).collect(),
        warnings,
    )
}

/// 当前应注册进 `ToolRegistry` 的自定义工具（`active && enabled`）。
pub fn load_active(paths: &Paths, cwd: Option<&Path>) -> Vec<Arc<dyn wc_tools::Tool>> {
    let (items, warnings) = collect(paths, cwd);
    for warning in warnings {
        tracing::warn!(%warning, "custom-tools.json 有问题（已跳过）");
    }
    let mut tools: Vec<Arc<dyn wc_tools::Tool>> = Vec::new();
    for item in items {
        if !item.active || !item.spec.is_enabled() || item.spec.validate().is_err() {
            continue;
        }
        match &item.spec {
            CustomToolSpec::Http { .. } => {
                tools.push(Arc::new(HttpTool::from_spec(item.spec)) as Arc<dyn wc_tools::Tool>);
            }
            CustomToolSpec::Script { file, .. } => {
                let script_path = item.script_dir.join(file);
                if !script_path.is_file() {
                    tracing::warn!(
                        tool = item.spec.name(),
                        path = %script_path.display(),
                        "脚本文件不存在（已跳过）"
                    );
                    continue;
                }
                tools
                    .push(Arc::new(ScriptTool::new(item.spec, script_path))
                        as Arc<dyn wc_tools::Tool>);
            }
        }
    }
    tools
}

/// 保存/更新一条自定义工具配置。
pub fn save(
    paths: &Paths,
    cwd: Option<&Path>,
    scope: &str,
    body: SaveCustomToolBody,
) -> Result<PathBuf, String> {
    let name = body.name.trim().to_string();
    // 先校验工具名：脚本文件名由 name 拼接，必须先拦住路径穿越/非法字符再落盘
    wc_tools::validate_cli_tool_name(&name)?;
    let (config_path, script_dir) = match scope {
        "global" => (global_file(paths), global_script_dir(paths)),
        "project" => {
            let cwd = cwd.ok_or_else(|| "项目级自定义工具需要指定 cwd".to_string())?;
            (project_file(cwd), project_script_dir(cwd))
        }
        other => return Err(format!("scope 只能是 global / project，得到 {other}")),
    };
    let mut specs = read_specs(&config_path)?;
    let existing = specs.iter().find(|spec| spec.name() == name).cloned();
    let enabled = body.enabled.unwrap_or_else(|| match &existing {
        Some(spec) => spec.is_enabled(),
        None => true,
    });
    let existing_timeout = match &existing {
        Some(CustomToolSpec::Http {
            timeout_seconds, ..
        })
        | Some(CustomToolSpec::Script {
            timeout_seconds, ..
        }) => *timeout_seconds,
        None => None,
    };
    let timeout_seconds = body.timeout_seconds.or(existing_timeout);
    let kind = body.kind.trim().to_ascii_lowercase();
    let mut pending_script: Option<(PathBuf, String)> = None;
    let spec = match kind.as_str() {
        "http" => {
            let url = body
                .url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .ok_or_else(|| "HTTP 工具需要 url".to_string())?
                .to_string();
            let method = body
                .method
                .as_deref()
                .map(|method| method.trim().to_ascii_uppercase())
                .filter(|method| !method.is_empty());
            CustomToolSpec::Http {
                name: name.clone(),
                description: body
                    .description
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty()),
                method,
                url,
                headers: body.headers.unwrap_or_default(),
                body: body.body,
                risk: body.risk,
                params: body.params,
                enabled: Some(enabled),
                timeout_seconds,
            }
        }
        "script" => {
            let runtime = body
                .runtime
                .as_deref()
                .map(str::trim)
                .filter(|runtime| !runtime.is_empty())
                .ok_or_else(|| "脚本工具需要 runtime".to_string())?
                .to_string();
            if !wc_tools::SCRIPT_RUNTIMES.contains(&runtime.as_str()) {
                return Err(format!(
                    "不支持的脚本运行时：{runtime}（允许 {}）",
                    wc_tools::SCRIPT_RUNTIMES.join("/")
                ));
            }
            let file = format!("{name}.{}", script_ext(&runtime));
            let script_path = script_dir.join(&file);
            let code = body.code.filter(|code| !code.trim().is_empty());
            match &code {
                Some(code) => {
                    if code.len() > MAX_SCRIPT_BYTES {
                        return Err(format!(
                            "脚本代码过大（{} 字节，上限 {} 字节）",
                            code.len(),
                            MAX_SCRIPT_BYTES
                        ));
                    }
                    pending_script = Some((script_path, code.clone()));
                }
                None => {
                    if !script_dir.join(&file).is_file() {
                        return Err("脚本工具需要 code（或已存在的脚本文件）".to_string());
                    }
                }
            }
            CustomToolSpec::Script {
                name: name.clone(),
                description: body
                    .description
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty()),
                runtime,
                file,
                risk: body.risk,
                params: body.params,
                enabled: Some(enabled),
                timeout_seconds,
            }
        }
        other => return Err(format!("kind 只能是 http / script，得到 {other}")),
    };
    // 先校验完整 spec 再写脚本文件/配置，避免非法条目留下文件。
    spec.validate()?;
    if let Some((script_path, code)) = pending_script {
        std::fs::create_dir_all(&script_dir)
            .map_err(|error| format!("创建脚本目录失败: {error}"))?;
        crate::prompts::write_atomic(&script_path, &code)?;
    }
    let new_script_file = match &spec {
        CustomToolSpec::Script { file, .. } => Some(file.clone()),
        _ => None,
    };
    specs.retain(|item| item.name() != name);
    specs.push(spec);
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("创建目录失败: {error}"))?;
    }
    let text =
        serde_json::to_string_pretty(&specs).map_err(|error| format!("序列化失败: {error}"))?;
    crate::prompts::write_atomic(&config_path, &text)?;
    // 更新后清掉不再使用的旧脚本文件（运行时变化或脚本→HTTP）
    if let Some(CustomToolSpec::Script { file: old_file, .. }) = &existing
        && Some(old_file) != new_script_file.as_ref()
        && !old_file.contains("..")
        && !old_file.contains('/')
        && !old_file.contains('\\')
    {
        let old_path = script_dir.join(old_file);
        if let Err(error) = std::fs::remove_file(&old_path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %old_path.display(), %error, "清理旧自定义工具脚本失败");
        }
    }
    Ok(config_path)
}

/// 删除一条自定义工具配置（连带删除脚本文件）。
pub fn delete(paths: &Paths, cwd: Option<&Path>, scope: &str, name: &str) -> Result<bool, String> {
    let (config_path, script_dir) = match scope {
        "global" => (global_file(paths), global_script_dir(paths)),
        "project" => {
            let cwd = cwd.ok_or_else(|| "项目级自定义工具需要指定 cwd".to_string())?;
            (project_file(cwd), project_script_dir(cwd))
        }
        other => return Err(format!("scope 只能是 global / project，得到 {other}")),
    };
    if !config_path.is_file() {
        return Ok(false);
    }
    let mut specs = read_specs(&config_path)?;
    let before = specs.len();
    let removed_script = specs.iter().find_map(|spec| match spec {
        CustomToolSpec::Script {
            name: spec_name,
            file,
            ..
        } if spec_name == name => Some(file.clone()),
        _ => None,
    });
    specs.retain(|item| item.name() != name);
    if specs.len() == before {
        return Ok(false);
    }
    if let Some(file) = removed_script
        && !file.contains("..")
        && !file.contains('/')
        && !file.contains('\\')
    {
        let script_path = script_dir.join(file);
        if let Err(error) = std::fs::remove_file(&script_path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %script_path.display(), %error, "清理自定义工具脚本失败");
        }
    }
    let text =
        serde_json::to_string_pretty(&specs).map_err(|error| format!("序列化失败: {error}"))?;
    crate::prompts::write_atomic(&config_path, &text)?;
    Ok(true)
}

// ---------------------------------------------------------------- API

/// `GET /api/custom-tools?cwd=`
pub async fn list_custom_tools(
    State(state): State<Arc<AppState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let cwd = crate::api::prompts_cwd(
        query.get("cwd").map(String::as_str),
        query.get("session_id").map(String::as_str),
    )?;
    let (entries, warnings) = list(&state.paths, cwd.as_deref());
    Ok(Json(json!({ "tools": entries, "warnings": warnings })))
}

/// `POST /api/custom-tools` 的请求体。
#[derive(Debug, Deserialize)]
pub struct SaveCustomToolBody {
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub risk: Option<String>,
    #[serde(default)]
    pub params: Option<Value>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub runtime: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
}

/// `POST /api/custom-tools`：新建/更新。
pub async fn save_custom_tool(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SaveCustomToolBody>,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let scope = body.scope.clone().unwrap_or_else(|| "global".to_string());
    let cwd = crate::api::prompts_cwd(body.cwd.as_deref(), None)?;
    let path = save(&state.paths, cwd.as_deref(), &scope, body)
        .map_err(|message| HttpError::new(ErrorCode::Validation, message))?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "saved": true, "path": path.to_string_lossy() })),
    ))
}

/// `DELETE /api/custom-tools/{name}?scope=&cwd=`
pub async fn delete_custom_tool(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let scope = query.get("scope").map(String::as_str).unwrap_or("global");
    let cwd = crate::api::prompts_cwd(query.get("cwd").map(String::as_str), None)?;
    let removed = delete(&state.paths, cwd.as_deref(), scope, &name)
        .map_err(|message| HttpError::new(ErrorCode::Validation, message))?;
    if !removed {
        return Err(HttpError::new(
            ErrorCode::NotFound,
            format!("自定义工具不存在: {name}"),
        ));
    }
    Ok(Json(json!({ "deleted": true })))
}
