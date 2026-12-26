//! CLI-tool 与 MCP 配置的读取（§5.1，M6）。
//!
//! - `cli-tools.json`（全局 `<home>/cli-tools.json` + 项目 `<cwd>/.wind-chalk/cli-tools.json`，项目级需信任）：
//!   注册成 `wc_tools::CliTool`，进 `ToolRegistry`，风险档由配置声明并照常走风险上限/审批门。
//! - `mcp.json`（全局 + 项目级，需信任）：本批只做**校验与展示**（不会拉起 stdio MCP server，见 m6-verification 偏差）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use wc_store::Paths;
use wc_tools::{CliTool, CliToolSpec, parse_cli_tools, validate_cli_tool_name};

/// 一条 CLI-tool（列表视图）。
#[derive(Debug, Clone, Serialize)]
pub struct CliToolEntry {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub description: Option<String>,
    pub risk: String,
    pub params: Option<Value>,
    pub enabled: bool,
    /// `global` / `project`
    pub source: String,
    pub path: String,
    /// 项目级未信任时为 false（不会被注册）。
    pub active: bool,
    pub trusted: bool,
}

/// 一条 MCP server 配置（列表视图）。
#[derive(Debug, Clone, Serialize)]
pub struct McpServerEntry {
    pub name: String,
    /// `stdio` / `http` / `sse`
    pub transport: String,
    pub url: Option<String>,
    pub command: String,
    pub args: Vec<String>,
    /// 请求头名称（不暴露具体值，避免泄露 token）。
    pub header_names: Vec<String>,
    /// 请求头具体值（`skip_serializing`，仅供 probe 重连使用）。
    #[serde(skip_serializing)]
    pub headers: BTreeMap<String, String>,
    /// 子进程环境变量（`skip_serializing`，仅供 probe 重连使用，不向前端暴露值）。
    #[serde(skip_serializing)]
    pub env: BTreeMap<String, String>,
    pub risk: String,
    pub enabled: bool,
    pub source: String,
    pub path: String,
    pub active: bool,
    pub trusted: bool,
}

fn global_cli_file(paths: &Paths) -> PathBuf {
    paths.home.join("cli-tools.json")
}

fn project_cli_file(cwd: &Path) -> PathBuf {
    cwd.join(".wind-chalk").join("cli-tools.json")
}

fn global_mcp_file(paths: &Paths) -> PathBuf {
    paths.home.join("mcp.json")
}

fn project_mcp_file(cwd: &Path) -> PathBuf {
    cwd.join(".wind-chalk").join("mcp.json")
}

fn read_specs(path: &Path) -> Result<Vec<CliToolSpec>, String> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("读取 {} 失败: {error}", path.display()))?;
    parse_cli_tools(&text)
}

fn to_entry(
    spec: CliToolSpec,
    source: &str,
    path: &Path,
    trusted: bool,
    active: bool,
) -> CliToolEntry {
    CliToolEntry {
        name: spec.name,
        command: spec.command,
        args: spec.args,
        description: spec.description,
        risk: spec.risk.unwrap_or_else(|| "medium".to_string()),
        params: spec.params,
        enabled: spec.enabled.unwrap_or(true),
        source: source.to_string(),
        path: path.to_string_lossy().to_string(),
        active,
        trusted,
    }
}

/// 列出 CLI-tool（全局 + 项目级；项目级未信任时 `active=false`；同名项目级仅在已信任时覆盖全局）。
pub fn list(paths: &Paths, cwd: Option<&Path>) -> (Vec<CliToolEntry>, Vec<String>) {
    let mut entries: Vec<CliToolEntry> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let global_path = global_cli_file(paths);
    match read_specs(&global_path) {
        Ok(specs) => entries.extend(
            specs
                .into_iter()
                .map(|spec| to_entry(spec, "global", &global_path, true, true)),
        ),
        Err(error) => warnings.push(error),
    }
    if let Some(cwd) = cwd {
        let path = project_cli_file(cwd);
        if path.is_file() {
            let trusted = crate::trust::is_project_trusted(paths, cwd);
            match read_specs(&path) {
                Ok(specs) => {
                    for spec in specs {
                        let entry = to_entry(spec, "project", &path, trusted, trusted);
                        if entry.trusted
                            && let Some(existing) =
                                entries.iter_mut().find(|item| item.name == entry.name)
                        {
                            *existing = entry;
                            continue;
                        }
                        if !entry.trusted && entries.iter().any(|item| item.name == entry.name) {
                            // 未信任的项目级同名不覆盖全局，也不额外列出（避免误以为生效）
                            continue;
                        }
                        entries.push(entry);
                    }
                }
                Err(error) => warnings.push(error),
            }
        }
    }
    (entries, warnings)
}

/// 当前应注册进 `ToolRegistry` 的 CLI-tool（`active && enabled`）。
pub fn load_active(paths: &Paths, cwd: Option<&Path>) -> Vec<CliTool> {
    let (entries, warnings) = list(paths, cwd);
    for warning in warnings {
        tracing::warn!(%warning, "cli-tools.json 有问题（已跳过）");
    }
    entries
        .into_iter()
        .filter(|entry| entry.active && entry.enabled)
        .map(|entry| {
            CliTool::from_spec(CliToolSpec {
                name: entry.name,
                command: entry.command,
                args: entry.args,
                description: entry.description,
                risk: Some(entry.risk),
                params: entry.params,
                enabled: Some(true),
            })
        })
        .collect()
}

/// 读取指定 scope/name 的现有配置（更新时保留未显式传入的字段）。
pub fn existing_spec(
    paths: &Paths,
    cwd: Option<&Path>,
    scope: &str,
    name: &str,
) -> Option<CliToolSpec> {
    let path = match scope {
        "global" => global_cli_file(paths),
        "project" => project_cli_file(cwd?),
        _ => return None,
    };
    read_specs(&path)
        .ok()?
        .into_iter()
        .find(|spec| spec.name == name)
}

/// 保存/更新一条 CLI-tool 配置。
pub fn save(
    paths: &Paths,
    cwd: Option<&Path>,
    scope: &str,
    spec: CliToolSpec,
) -> Result<PathBuf, String> {
    validate_cli_tool_name(&spec.name)?;
    if spec.command.trim().is_empty() {
        return Err("command 不能为空".to_string());
    }
    let path = match scope {
        "global" => global_cli_file(paths),
        "project" => {
            project_cli_file(cwd.ok_or_else(|| "项目级 CLI-tool 需要指定 cwd".to_string())?)
        }
        other => return Err(format!("scope 只能是 global / project，得到 {other}")),
    };
    let mut specs = read_specs(&path)?;
    specs.retain(|item| item.name != spec.name);
    specs.push(spec);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("创建目录失败: {error}"))?;
    }
    let text =
        serde_json::to_string_pretty(&specs).map_err(|error| format!("序列化失败: {error}"))?;
    crate::prompts::write_atomic(&path, &text)?;
    Ok(path)
}

/// 删除一条 CLI-tool 配置。
pub fn delete(paths: &Paths, cwd: Option<&Path>, scope: &str, name: &str) -> Result<bool, String> {
    let path = match scope {
        "global" => global_cli_file(paths),
        "project" => {
            project_cli_file(cwd.ok_or_else(|| "项目级 CLI-tool 需要指定 cwd".to_string())?)
        }
        other => return Err(format!("scope 只能是 global / project，得到 {other}")),
    };
    if !path.is_file() {
        return Ok(false);
    }
    let mut specs = read_specs(&path)?;
    let before = specs.len();
    specs.retain(|item| item.name != name);
    if specs.len() == before {
        return Ok(false);
    }
    let text =
        serde_json::to_string_pretty(&specs).map_err(|error| format!("序列化失败: {error}"))?;
    crate::prompts::write_atomic(&path, &text)?;
    Ok(true)
}

fn read_mcp_configs(path: &Path) -> Result<Vec<wc_tools::McpServerConfig>, String> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("读取 {} 失败: {error}", path.display()))?;
    wc_tools::parse_mcp_config(&text)
}

/// 收集到的一条 MCP 配置（含来源与信任状态）。
struct CollectedMcp {
    config: wc_tools::McpServerConfig,
    source: String,
    path: String,
    active: bool,
    trusted: bool,
}

/// 收集 MCP 配置（全局 + 项目级；项目级未信任不生效；同名时已信任的项目级覆盖全局）。
fn collect_mcp(paths: &Paths, cwd: Option<&Path>) -> (Vec<CollectedMcp>, Vec<String>) {
    let mut entries: Vec<CollectedMcp> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let global_path = global_mcp_file(paths);
    match read_mcp_configs(&global_path) {
        Ok(configs) => entries.extend(configs.into_iter().map(|config| CollectedMcp {
            config,
            source: "global".to_string(),
            path: global_path.to_string_lossy().to_string(),
            active: true,
            trusted: true,
        })),
        Err(error) => warnings.push(error),
    }
    if let Some(cwd) = cwd {
        let path = project_mcp_file(cwd);
        if path.is_file() {
            let trusted = crate::trust::is_project_trusted(paths, cwd);
            match read_mcp_configs(&path) {
                Ok(configs) => {
                    for config in configs {
                        let entry = CollectedMcp {
                            config,
                            source: "project".to_string(),
                            path: path.to_string_lossy().to_string(),
                            active: trusted,
                            trusted,
                        };
                        let name = entry.config.name.clone();
                        if let Some(existing) =
                            entries.iter_mut().find(|item| item.config.name == name)
                        {
                            if entry.trusted {
                                *existing = entry;
                            }
                        } else {
                            entries.push(entry);
                        }
                    }
                }
                Err(error) => warnings.push(error),
            }
        }
    }
    (entries, warnings)
}
/// 列出 MCP server 配置（全局 + 项目级；项目级未信任不生效）。
pub fn mcp_servers(paths: &Paths, cwd: Option<&Path>) -> (Vec<McpServerEntry>, Vec<String>) {
    let (collected, warnings) = collect_mcp(paths, cwd);
    let entries = collected
        .into_iter()
        .map(|entry| {
            let transport = entry
                .config
                .transport_kind()
                .map(|kind| kind.as_str().to_string())
                .unwrap_or_else(|_| "stdio".to_string());
            let header_names = entry.config.headers.keys().cloned().collect();
            McpServerEntry {
                risk: entry
                    .config
                    .risk
                    .clone()
                    .unwrap_or_else(|| "medium".to_string()),
                enabled: entry.config.is_enabled(),
                name: entry.config.name,
                transport,
                url: entry.config.url,
                command: entry.config.command,
                args: entry.config.args,
                header_names,
                headers: entry.config.headers,
                env: entry.config.env,
                source: entry.source,
                path: entry.path,
                active: entry.active,
                trusted: entry.trusted,
            }
        })
        .collect();
    (entries, warnings)
}

/// 启动当前生效的 MCP server（`active && enabled`），返回可注册的工具与失败告警。
///
/// 握手/列表有超时（默认 10s）；失败的 server 只记 warning，不影响其它 server。
pub async fn connect_mcp_servers(
    paths: &Paths,
    cwd: Option<&Path>,
    timeout: std::time::Duration,
) -> (Vec<std::sync::Arc<dyn wc_tools::Tool>>, Vec<String>) {
    let (collected, mut warnings) = collect_mcp(paths, cwd);
    let mut tools: Vec<std::sync::Arc<dyn wc_tools::Tool>> = Vec::new();
    for entry in collected {
        if !entry.active || !entry.config.is_enabled() {
            continue;
        }
        let source = entry.source;
        let config = entry.config;
        match wc_tools::connect_server_tools(&config, timeout).await {
            Ok(server_tools) => {
                if server_tools.is_empty() {
                    warnings.push(format!(
                        "MCP server {}（{source}）启动了但没有声明任何工具",
                        config.name
                    ));
                }
                tools.extend(server_tools);
            }
            Err(error) => warnings.push(format!(
                "MCP server {}（{source}）启动失败，已跳过：{error}",
                config.name
            )),
        }
    }
    (tools, warnings)
}
#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> (Paths, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::resolve(Some(dir.path()), Some(dir.path()), &|_| None).unwrap();
        paths.ensure().unwrap();
        (paths, dir)
    }

    #[test]
    fn global_cli_tools_load_and_project_ones_need_trust() {
        let (paths, dir) = home();
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&cwd).unwrap();

        let spec = CliToolSpec {
            name: "git-status".into(),
            command: "git".into(),
            args: vec!["status".into(), "--short".into()],
            description: Some("查看工作区状态".into()),
            risk: Some("low".into()),
            params: None,
            enabled: Some(true),
        };
        save(&paths, None, "global", spec.clone()).unwrap();
        let (entries, warnings) = list(&paths, None);
        assert!(warnings.is_empty());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "git-status");
        assert!(entries[0].active);

        // 项目级同名（不同命令），未信任时全局版继续生效
        let mut project_spec = spec.clone();
        project_spec.command = "echo".into();
        save(&paths, Some(&cwd), "project", project_spec.clone()).unwrap();
        let (entries, _) = list(&paths, Some(&cwd));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source, "global");
        assert_eq!(entries[0].command, "git");
        assert_eq!(load_active(&paths, Some(&cwd)).len(), 1);
        assert_eq!(
            wc_tools::Tool::spec(&load_active(&paths, Some(&cwd))[0]).name,
            "git-status"
        );

        // 信任后项目级覆盖全局
        crate::trust::approve(&paths, &cwd).unwrap();
        let (entries, _) = list(&paths, Some(&cwd));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source, "project");
        assert_eq!(entries[0].command, "echo");
        assert!(entries[0].active);

        // 再加一条项目级独有的：写文件后信任失效（内容变了），需要重新信任才生效
        let mut extra = spec.clone();
        extra.name = "proj-only".into();
        save(&paths, Some(&cwd), "project", extra).unwrap();
        assert_eq!(
            load_active(&paths, Some(&cwd)).len(),
            1,
            "改动配置后需重新信任"
        );
        crate::trust::approve(&paths, &cwd).unwrap();
        assert_eq!(load_active(&paths, Some(&cwd)).len(), 2);
        std::fs::write(
            cwd.join(".wind-chalk").join("cli-tools.json"),
            String::from("["),
        )
        .unwrap();
        let (entries, warnings) = list(&paths, Some(&cwd));
        assert_eq!(warnings.len(), 1, "坏 JSON 应给出告警");
        assert_eq!(entries.len(), 1, "只剩全局那条");
    }

    #[test]
    fn cli_tool_crud_and_validation() {
        let (paths, dir) = home();
        let spec = CliToolSpec {
            name: "say-hi".into(),
            command: "echo".into(),
            args: vec!["hi".into()],
            description: None,
            risk: None,
            params: None,
            enabled: None,
        };
        save(&paths, None, "global", spec.clone()).unwrap();
        // 同名覆盖
        save(&paths, None, "global", spec.clone()).unwrap();
        assert_eq!(list(&paths, None).0.len(), 1);

        let bad = CliToolSpec {
            name: "read".into(),
            ..spec.clone()
        };
        assert!(save(&paths, None, "global", bad).is_err());

        // 项目级需要 cwd
        assert!(save(&paths, None, "project", spec.clone()).is_err());
        let cwd = dir.path().join("p");
        std::fs::create_dir_all(&cwd).unwrap();
        save(&paths, Some(&cwd), "project", spec.clone()).unwrap();

        assert!(delete(&paths, None, "global", "say-hi").unwrap());
        assert!(!delete(&paths, None, "global", "say-hi").unwrap());
        assert!(delete(&paths, Some(&cwd), "project", "say-hi").unwrap());
    }

    #[test]
    fn mcp_servers_list_honours_trust_gate() {
        let (paths, dir) = home();
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(cwd.join(".wind-chalk")).unwrap();
        std::fs::write(
            cwd.join(".wind-chalk").join("mcp.json"),
            r#"{"servers":[{"name":"fs","command":"npx","args":["-y","@mcp/fs"]}]}"#,
        )
        .unwrap();
        let (entries, warnings) = mcp_servers(&paths, Some(&cwd));
        assert!(warnings.is_empty());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "fs");
        assert_eq!(entries[0].source, "project");
        assert!(!entries[0].trusted);
        assert!(!entries[0].active, "未信任的项目 MCP 配置不生效");

        crate::trust::approve(&paths, &cwd).unwrap();
        let (entries, _) = mcp_servers(&paths, Some(&cwd));
        assert!(entries[0].active);

        // 全局坏 JSON 给出告警
        std::fs::write(paths.home.join("mcp.json"), "nope").unwrap();
        let (_entries, warnings) = mcp_servers(&paths, None);
        assert_eq!(warnings.len(), 1);
    }

    #[tokio::test]
    async fn connect_mcp_servers_registers_tools_and_warns_on_failures() {
        let (paths, dir) = home();
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(cwd.join(".wind-chalk")).unwrap();
        let mcp_file = cwd.join(".wind-chalk").join("mcp.json");
        // 一个必然启动失败的 server
        std::fs::write(
            &mcp_file,
            r#"{"servers":[{"name":"broken","command":"definitely-not-a-real-binary-wc"}]}"#,
        )
        .unwrap();
        // 未信任：不尝试启动，也不告警
        let (tools, warnings) =
            connect_mcp_servers(&paths, Some(&cwd), std::time::Duration::from_secs(2)).await;
        assert!(tools.is_empty());
        assert!(
            warnings.is_empty(),
            "未信任的配置不应该被启动: {warnings:?}"
        );

        crate::trust::approve(&paths, &cwd).unwrap();
        let (tools, warnings) =
            connect_mcp_servers(&paths, Some(&cwd), std::time::Duration::from_secs(2)).await;
        assert!(tools.is_empty());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("broken") && warnings[0].contains("启动失败"),
            "{warnings:?}"
        );

        // 如果装了 node：写一个真的 MCP server，应该能注册出 mcp__demo__shout
        let has_node = std::process::Command::new("node")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !has_node {
            return;
        }
        let script = r#"
const readline = require('readline');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  if (req.id === undefined) return;
  let result = {};
  if (req.method === 'initialize') result = { protocolVersion: '2024-11-05', capabilities: { tools: {} } };
  else if (req.method === 'tools/list') result = { tools: [{ name: 'shout', description: '转大写', inputSchema: { type: 'object', properties: { text: { type: 'string' } } } }] };
  else if (req.method === 'tools/call') result = { content: [{ type: 'text', text: String(req.params.arguments.text || '').toUpperCase() }] };
  process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: req.id, result }) + '\n');
});
"#;
        let config = serde_json::json!({
            "servers": [{
                "name": "demo",
                "command": "node",
                "args": ["-e", script],
                "risk": "low"
            }]
        });
        std::fs::write(&mcp_file, config.to_string()).unwrap();
        crate::trust::approve(&paths, &cwd).unwrap();
        let (tools, warnings) =
            connect_mcp_servers(&paths, Some(&cwd), std::time::Duration::from_secs(10)).await;
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "mcp__demo__shout");
        assert_eq!(tools[0].risk(), wc_tools::RiskLevel::Low);
    }
}
