//! 启动引导配置（`config.json`，只读）。
//!
//! §3.1 定稿：**运行时配置的唯一事实源是 SQLite**；`config.json` 只保留启动期
//! 引导项（绑定地址/端口、鉴权模式、home/web 目录、日志级别、可信代理）。
//! 出现历史运行时键（`roles` / `fallbacks` / `compaction` / …）时告警并忽略。

use serde::{Deserialize, Serialize};

/// 出现在 `config.json` 里但已迁到 DB 的键（启动时告警并忽略）。
pub const LEGACY_RUNTIME_KEYS: &[&str] = &[
    "roles",
    "fallbacks",
    "role_preset",
    "compaction",
    "context",
    "tools",
    "limits",
    "escalation",
    "approval",
    "boundary",
    "budget",
    "mcp",
    "cli_tools",
];

/// `config.json` 的服务器段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerSection {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// 显式允许的 `Host` 头白名单（非回环绑定时**必须**配，否则非回环访问一律 403）。
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
}

impl Default for ServerSection {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            allowed_hosts: Vec::new(),
        }
    }
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    8888
}

/// 启动引导配置（反序列化目标；未知字段忽略，但历史运行时键会被单独告警）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootstrapConfig {
    #[serde(default)]
    pub server: ServerSection,
    /// `auto`（默认）| `required`。
    #[serde(default)]
    pub auth: Option<String>,
    /// 覆盖 `~/.wind-chalk`。
    #[serde(default)]
    pub home: Option<String>,
    /// 覆盖静态资源目录（`web/`）。
    #[serde(default)]
    pub web_dir: Option<String>,
    /// 覆盖 SQLite 数据库文件路径（`--db > WIND_CHALK_DB > config.json > <home>/data/wind-chalk.db`）。
    #[serde(default)]
    pub db_path: Option<String>,
    /// `error|warn|info|debug|trace`。
    #[serde(default)]
    pub log_level: Option<String>,
    /// 仅当显式配置时才信任代理头（默认不信任）。
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
}

impl BootstrapConfig {
    /// 从 JSON 文本解析。语法错误带上字段位置（由 serde_json 给出）。
    pub fn from_json(text: &str) -> Result<Self, String> {
        serde_json::from_str::<Self>(text).map_err(|error| error.to_string())
    }
}

/// 在原始 JSON 里找出已废弃的运行时键（返回键名，供启动告警）。
pub fn legacy_keys_present(raw: &serde_json::Value) -> Vec<String> {
    let mut found = Vec::new();
    if let Some(map) = raw.as_object() {
        for key in LEGACY_RUNTIME_KEYS {
            if map.contains_key(*key) {
                found.push((*key).to_string());
            }
        }
    }
    found
}

/// CLI 覆盖项（`--addr` / `--port` / `--host`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliOverrides {
    pub addr: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
}

/// 解析后的生效配置（含覆盖来源，供 `/api/health` 与设置页展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedServer {
    pub host: String,
    pub port: u16,
    /// 实际监听地址（`host:port`）。
    pub bind_addr: String,
    pub allowed_hosts: Vec<String>,
    pub auth_mode: AuthMode,
    /// 每项的来源：`cli` / `env` / `config` / `default`。
    pub port_source: Source,
    pub host_source: Source,
}

/// 配置项来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Cli,
    Env,
    Config,
    Default,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Env => "env",
            Self::Config => "config",
            Self::Default => "default",
        }
    }
}

/// 鉴权模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    /// loopback 免登录；非回环自动启用 setup/login。
    Auto,
    /// 即使 loopback 也要求登录。
    Required,
}

impl AuthMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Required => "required",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "required" => Some(Self::Required),
            _ => None,
        }
    }
}

/// 把 CLI / 环境变量 / `config.json` 合成为生效的服务器配置（优先级：CLI > env > config > default）。
pub fn resolve_server(
    cli: &CliOverrides,
    env: &dyn Fn(&str) -> Option<String>,
    config: &BootstrapConfig,
) -> Result<ResolvedServer, String> {
    let mut host = config.server.host.clone();
    let mut host_source = Source::Config;
    let mut port = config.server.port;
    let mut port_source = Source::Config;

    if config.server.host == default_host() && config.server.port == default_port() {
        // 没有显式配置（默认值）时来源记为 default，便于 UI 说明。
        host_source = Source::Default;
        port_source = Source::Default;
    }

    if let Some(value) = env("WIND_CHALK_HOST").filter(|v| !v.trim().is_empty()) {
        host = value.trim().to_string();
        host_source = Source::Env;
    }
    if let Some(value) = env("WIND_CHALK_PORT").filter(|v| !v.trim().is_empty()) {
        port = value
            .trim()
            .parse::<u16>()
            .map_err(|_| format!("WIND_CHALK_PORT 不是合法端口: {value}"))?;
        port_source = Source::Env;
    }

    // `--addr` 形如 `127.0.0.1:8888` 或 `[::1]:8888`，直接拆成 host/port。
    if let Some(addr) = cli.addr.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        let (parsed_host, parsed_port) = split_addr(addr)?;
        host = parsed_host;
        port = parsed_port;
        host_source = Source::Cli;
        port_source = Source::Cli;
    }
    if let Some(value) = cli.host.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        host = value.to_string();
        host_source = Source::Cli;
    }
    if let Some(value) = cli.port {
        port = value;
        port_source = Source::Cli;
    }

    if port == 0 {
        return Err("端口不能为 0".to_string());
    }

    let auth_mode = match config.auth.as_deref() {
        Some(text) => AuthMode::parse(text)
            .ok_or_else(|| format!("config.server.auth 只支持 auto / required，得到 {text}"))?,
        None => AuthMode::Auto,
    };

    let bind_addr = format_bind_addr(&host, port);
    let mut allowed_hosts = config.server.allowed_hosts.clone();
    for entry in &mut allowed_hosts {
        *entry = entry.trim().to_ascii_lowercase();
    }
    allowed_hosts.retain(|entry| !entry.is_empty());

    Ok(ResolvedServer {
        host,
        port,
        bind_addr,
        allowed_hosts,
        auth_mode,
        port_source,
        host_source,
    })
}

/// 拆 `host:port`（支持 `[::1]:8888` 与裸 IPv6 `::1` 不带端口时回退错误）。
pub fn split_addr(addr: &str) -> Result<(String, u16), String> {
    if let Some(rest) = addr.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return Err(format!("--addr 缺少右括号: {addr}"));
        };
        let port_text = tail
            .strip_prefix(':')
            .ok_or_else(|| format!("--addr 缺少端口: {addr}"))?;
        let port = port_text
            .parse::<u16>()
            .map_err(|_| format!("--addr 端口不合法: {addr}"))?;
        return Ok((format!("[{host}]"), port));
    }
    let (host, port_text) = addr
        .rsplit_once(':')
        .ok_or_else(|| format!("--addr 需要 host:port 形式: {addr}"))?;
    if host.contains(':') {
        return Err(format!("IPv6 地址请写成 [::1]:8888 形式: {addr}"));
    }
    let port = port_text
        .parse::<u16>()
        .map_err(|_| format!("--addr 端口不合法: {addr}"))?;
    Ok((host.to_string(), port))
}

fn format_bind_addr(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// 是否回环绑定（`127.0.0.1` / `::1` / `localhost`）。
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    matches!(host, "127.0.0.1" | "::1" | "localhost")
}

/// 默认允许的 `Host` 头（回环名 + 显式白名单）；非回环绑定时不自动放开。
pub fn effective_allowed_hosts(server: &ResolvedServer) -> Vec<String> {
    let mut allowed = vec![
        format!("127.0.0.1:{}", server.port),
        format!("localhost:{}", server.port),
        format!("[::1]:{}", server.port),
    ];
    allowed.extend(server.allowed_hosts.iter().cloned());
    allowed.sort();
    allowed.dedup();
    allowed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |key| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (*value).to_string())
        }
    }

    #[test]
    fn defaults_are_loopback_8888() {
        let resolved = resolve_server(
            &CliOverrides::default(),
            &no_env,
            &BootstrapConfig::default(),
        )
        .expect("defaults resolve");
        assert_eq!(resolved.host, "127.0.0.1");
        assert_eq!(resolved.port, 8888);
        assert_eq!(resolved.bind_addr, "127.0.0.1:8888");
        assert_eq!(resolved.port_source, Source::Default);
        assert_eq!(resolved.auth_mode, AuthMode::Auto);
    }

    #[test]
    fn priority_is_cli_over_env_over_config_over_default() {
        let config = BootstrapConfig {
            server: ServerSection {
                host: "127.0.0.1".into(),
                port: 9000,
                allowed_hosts: vec![],
            },
            ..Default::default()
        };
        let env = env_of(&[("WIND_CHALK_PORT", "9100")]);

        // env 赢过 config（config 的 9000 被覆盖）
        let resolved = resolve_server(&CliOverrides::default(), &env, &config).unwrap();
        assert_eq!(resolved.port, 9100);
        assert_eq!(resolved.port_source, Source::Env);

        // CLI 赢过 env
        let cli = CliOverrides {
            port: Some(9200),
            ..Default::default()
        };
        let resolved = resolve_server(&cli, &env, &config).unwrap();
        assert_eq!(resolved.port, 9200);
        assert_eq!(resolved.port_source, Source::Cli);
        assert_eq!(resolved.host_source, Source::Config);
    }

    #[test]
    fn addr_flag_splits_ipv4_and_ipv6() {
        let cli = CliOverrides {
            addr: Some("0.0.0.0:8899".into()),
            ..Default::default()
        };
        let resolved = resolve_server(&cli, &no_env, &BootstrapConfig::default()).unwrap();
        assert_eq!((resolved.host.as_str(), resolved.port), ("0.0.0.0", 8899));

        let cli = CliOverrides {
            addr: Some("[::1]:8898".into()),
            ..Default::default()
        };
        let resolved = resolve_server(&cli, &no_env, &BootstrapConfig::default()).unwrap();
        assert_eq!(resolved.host, "[::1]");
        assert_eq!(resolved.port, 8898);
        assert_eq!(resolved.bind_addr, "[::1]:8898");
    }

    #[test]
    fn bad_inputs_are_rejected_with_actionable_messages() {
        let cli = CliOverrides {
            addr: Some("localhost".into()),
            ..Default::default()
        };
        let error = resolve_server(&cli, &no_env, &BootstrapConfig::default()).unwrap_err();
        assert!(error.contains("host:port"), "{error}");

        // 裸 IPv6 必须提示加方括号，而不是默默把 `:1` 当端口。
        let cli = CliOverrides {
            addr: Some("::1".into()),
            ..Default::default()
        };
        let error = resolve_server(&cli, &no_env, &BootstrapConfig::default()).unwrap_err();
        assert!(error.contains("IPv6"), "{error}");

        let env = env_of(&[("WIND_CHALK_PORT", "abc")]);
        let error = resolve_server(&CliOverrides::default(), &env, &BootstrapConfig::default())
            .unwrap_err();
        assert!(error.contains("WIND_CHALK_PORT"), "{error}");

        let config = BootstrapConfig {
            auth: Some("nope".into()),
            ..Default::default()
        };
        let error = resolve_server(&CliOverrides::default(), &no_env, &config).unwrap_err();
        assert!(error.contains("auto / required"), "{error}");
    }

    #[test]
    fn legacy_runtime_keys_are_detected() {
        let raw: serde_json::Value = serde_json::from_str(
            r#"{ "server": {"port": 8888}, "roles": {"executor": {"profile": "x"}}, "compaction": {"percent": 80} }"#,
        )
        .unwrap();
        let found = legacy_keys_present(&raw);
        assert!(found.contains(&"roles".to_string()), "{found:?}");
        assert!(found.contains(&"compaction".to_string()), "{found:?}");
        assert!(!found.contains(&"server".to_string()));
    }

    #[test]
    fn allowed_hosts_default_to_loopback_names_and_do_not_widen_on_wildcard_bind() {
        let cli = CliOverrides {
            addr: Some("0.0.0.0:8888".into()),
            ..Default::default()
        };
        let resolved = resolve_server(&cli, &no_env, &BootstrapConfig::default()).unwrap();
        assert!(!is_loopback_host(&resolved.host));
        let allowed = effective_allowed_hosts(&resolved);
        assert!(allowed.contains(&"127.0.0.1:8888".to_string()));
        assert!(allowed.iter().all(|entry| !entry.contains("0.0.0.0")));
    }

    #[test]
    fn explicit_allowed_hosts_are_lowercased_and_kept() {
        let config = BootstrapConfig {
            server: ServerSection {
                allowed_hosts: vec!["Chalk.Local:8888".into(), "  ".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let resolved = resolve_server(&CliOverrides::default(), &no_env, &config).unwrap();
        assert_eq!(resolved.allowed_hosts, vec!["chalk.local:8888".to_string()]);
    }

    #[test]
    fn bootstrap_config_parses_and_rejects_bad_json() {
        let parsed = BootstrapConfig::from_json(
            r#"{ "server": { "port": 8890 }, "auth": "required", "log_level": "debug" }"#,
        )
        .expect("valid config");
        assert_eq!(parsed.server.port, 8890);
        assert_eq!(parsed.auth.as_deref(), Some("required"));
        assert!(BootstrapConfig::from_json("{ not json }").is_err());
    }
}
