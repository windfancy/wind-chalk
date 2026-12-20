//! 命令行参数解析（手写，零依赖；`--help` 见 [`USAGE`]）。

use std::path::PathBuf;

/// 用法说明。
pub const USAGE: &str = "\
wind-chalk — 本地 Web 多模型任务智能体

用法:
  wind-chalk [serve] [选项]        启动服务（默认 127.0.0.1:8888）
  wind-chalk doctor [选项]         自检：目录/密钥/DB/锁/绑定地址/静态资源
  wind-chalk logs [--lines N] [--follow]  查看日志尾部；--follow 在 CLI 中实时滚动显示
  wind-chalk version               打印版本
  wind-chalk migrate status        打印库 schema 版本
  wind-chalk token new|revoke|list 管理本机 API token
  wind-chalk gc                   回收存储（删旧证据行 + 孤儿文件）
  wind-chalk export --session <id> [--out <zip>]  导出会话归档
  wind-chalk import --file <zip>  从导出归档恢复会话

选项:
  --host <host>        绑定地址（默认 127.0.0.1）
  --port <port>        端口（默认 8888）
  --addr <host:port>   一次性指定地址与端口（IPv6 写成 [::1]:8888）
  --home <dir>         主目录（默认 $WIND_CHALK_HOME 或 ~/.wind-chalk）
  --web-dir <dir>      静态资源目录（默认 <home>/web 或 ./web）
  --db <file>          SQLite 数据库文件路径（默认 <home>/data/wind-chalk.db）
  --log-level <level>  error|warn|info|debug|trace（默认 info）
  --approve            信任当前工作目录的项目级配置（仅本次进程有效）
  --session <id>       export 子命令：要导出的会话 id
  --out <path>         export 子命令：输出 zip 路径（缺省写入 data/exports/）
  --file <path>        import 子命令：要导入的 zip 路径
  -h, --help           打印本帮助";

/// 子命令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Serve,
    Doctor,
    Version,
    MigrateStatus,
    Token(TokenAction),
    Gc,
    Export,
    Import,
    Logs,
    Help,
}

/// `token` 子命令的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenAction {
    New,
    Revoke,
    List,
}

/// 通用选项。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Common {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub addr: Option<String>,
    pub home: Option<PathBuf>,
    pub web_dir: Option<PathBuf>,
    /// 覆盖 SQLite 数据库路径（`--db` > `WIND_CHALK_DB` > config.json `db_path`）。
    pub db: Option<PathBuf>,
    pub log_level: Option<String>,
    pub approve: bool,
    /// `export`：会话 id。
    pub session: Option<String>,
    /// `export`：输出 zip 路径。
    pub out: Option<PathBuf>,
    /// `import`：输入 zip 路径。
    pub file: Option<PathBuf>,
    /// `logs`：显示尾部行数（默认 100）。
    pub lines: Option<usize>,
    /// `logs`：--follow 实时滚动。
    pub follow: bool,
}

impl Common {
    /// 转成 `wc-core` 的覆盖项。
    pub fn overrides(&self) -> wc_core::config::CliOverrides {
        wc_core::config::CliOverrides {
            addr: self.addr.clone(),
            host: self.host.clone(),
            port: self.port,
        }
    }
}

/// 解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cli {
    pub command: Command,
    pub common: Common,
}

/// 解析 `argv[1..]`。
pub fn parse(args: &[String]) -> Result<Cli, String> {
    let mut common = Common::default();
    let mut command: Option<Command> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut index = 0usize;

    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "-h" | "--help" => {
                return Ok(Cli {
                    command: Command::Help,
                    common,
                });
            }
            "--approve" => common.approve = true,
            "--host" => common.host = Some(take_value(args, &mut index, "--host")?),
            "--port" => {
                let text = take_value(args, &mut index, "--port")?;
                let port = text
                    .parse::<u16>()
                    .map_err(|_| format!("--port 不是合法端口: {text}"))?;
                common.port = Some(port);
            }
            "--addr" => common.addr = Some(take_value(args, &mut index, "--addr")?),
            "--home" => common.home = Some(PathBuf::from(take_value(args, &mut index, "--home")?)),
            "--web-dir" => {
                common.web_dir = Some(PathBuf::from(take_value(args, &mut index, "--web-dir")?))
            }
            "--db" => common.db = Some(PathBuf::from(take_value(args, &mut index, "--db")?)),
            "--lines" => {
                let raw = take_value(args, &mut index, "--lines")?;
                common.lines = Some(
                    raw.parse::<usize>()
                        .map_err(|_| "--lines 需要非负整数".to_string())?,
                );
            }
            "--follow" | "-f" => common.follow = true,
            "--log-level" => common.log_level = Some(take_value(args, &mut index, "--log-level")?),
            "--session" => common.session = Some(take_value(args, &mut index, "--session")?),
            "--out" => common.out = Some(PathBuf::from(take_value(args, &mut index, "--out")?)),
            "--file" => common.file = Some(PathBuf::from(take_value(args, &mut index, "--file")?)),
            other if other.starts_with("--") => {
                return Err(format!("未知选项: {other}"));
            }
            other => positional.push(other.to_string()),
        }
        index += 1;
    }

    let mut positional = positional.into_iter();
    if let Some(name) = positional.next() {
        command = Some(match name.as_str() {
            "serve" => Command::Serve,
            "doctor" => Command::Doctor,
            "logs" => Command::Logs,
            "version" => Command::Version,
            "migrate" => {
                let sub = positional.next().unwrap_or_default();
                if sub == "status" {
                    Command::MigrateStatus
                } else {
                    return Err(format!("migrate 只支持 `status`，得到 `{sub}`"));
                }
            }
            "token" => {
                let sub = positional.next().unwrap_or_default();
                Command::Token(match sub.as_str() {
                    "new" => TokenAction::New,
                    "revoke" => TokenAction::Revoke,
                    "list" => TokenAction::List,
                    other => return Err(format!("token 只支持 new|revoke|list，得到 `{other}`")),
                })
            }
            "gc" => Command::Gc,
            "export" => {
                if common.session.is_none()
                    && let Some(value) = positional.next()
                {
                    common.session = Some(value);
                }
                Command::Export
            }
            "import" => {
                if common.file.is_none()
                    && let Some(value) = positional.next()
                {
                    common.file = Some(PathBuf::from(value));
                }
                Command::Import
            }
            other => return Err(format!("未知子命令: {other}")),
        });
    }
    if let Some(extra) = positional.next() {
        return Err(format!("多余的参数: {extra}"));
    }

    Ok(Cli {
        command: command.unwrap_or(Command::Serve),
        common,
    })
}

fn take_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    let Some(value) = args.get(*index + 1) else {
        return Err(format!("{flag} 缺少取值"));
    };
    *index += 1;
    Ok(value.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Cli, String> {
        let owned: Vec<String> = args.iter().map(|text| (*text).to_string()).collect();
        parse(&owned)
    }

    #[test]
    fn empty_args_means_serve() {
        let cli = parse_args(&[]).unwrap();
        assert_eq!(cli.command, Command::Serve);
        assert_eq!(cli.common, Common::default());
    }

    #[test]
    fn flags_after_command_are_collected() {
        let cli = parse_args(&["serve", "--host", "0.0.0.0", "--port", "8899"]).unwrap();
        assert_eq!(cli.command, Command::Serve);
        assert_eq!(cli.common.host.as_deref(), Some("0.0.0.0"));
        assert_eq!(cli.common.port, Some(8899));
    }

    #[test]
    fn addr_flag_is_parsed_into_overrides() {
        let cli = parse_args(&["--addr", "127.0.0.1:9000", "--home", "/tmp/wc"]).unwrap();
        let overrides = cli.common.overrides();
        assert_eq!(overrides.addr.as_deref(), Some("127.0.0.1:9000"));
        assert_eq!(cli.common.home, Some(PathBuf::from("/tmp/wc")));
    }

    #[test]
    fn subcommands_are_recognised() {
        assert_eq!(parse_args(&["doctor"]).unwrap().command, Command::Doctor);
        assert_eq!(parse_args(&["version"]).unwrap().command, Command::Version);
        assert_eq!(
            parse_args(&["migrate", "status"]).unwrap().command,
            Command::MigrateStatus
        );
        assert_eq!(
            parse_args(&["token", "new"]).unwrap().command,
            Command::Token(TokenAction::New)
        );
        assert_eq!(
            parse_args(&["token", "revoke"]).unwrap().command,
            Command::Token(TokenAction::Revoke)
        );
        assert_eq!(
            parse_args(&["token", "list"]).unwrap().command,
            Command::Token(TokenAction::List)
        );
        assert_eq!(parse_args(&["gc"]).unwrap().command, Command::Gc);
        let export = parse_args(&["export", "--session", "s_abc", "--out", "x.zip"]).unwrap();
        assert_eq!(export.command, Command::Export);
        assert_eq!(export.common.session.as_deref(), Some("s_abc"));
        assert_eq!(
            export.common.out.as_deref(),
            Some(std::path::Path::new("x.zip"))
        );
        let export_positional = parse_args(&["export", "s_pos"]).unwrap();
        assert_eq!(export_positional.common.session.as_deref(), Some("s_pos"));
        let import = parse_args(&["import", "--file", "a.zip"]).unwrap();
        assert_eq!(import.command, Command::Import);
        assert_eq!(
            import.common.file.as_deref(),
            Some(std::path::Path::new("a.zip"))
        );
        let import_positional = parse_args(&["import", "b.zip"]).unwrap();
        assert_eq!(
            import_positional.common.file.as_deref(),
            Some(std::path::Path::new("b.zip"))
        );
    }

    #[test]
    fn bad_input_is_rejected_with_guidance() {
        assert!(
            parse_args(&["--port", "abc"])
                .unwrap_err()
                .contains("--port")
        );
        assert!(parse_args(&["--port"]).unwrap_err().contains("缺少取值"));
        assert!(parse_args(&["--nope"]).unwrap_err().contains("未知选项"));
        assert!(
            parse_args(&["frobnicate"])
                .unwrap_err()
                .contains("未知子命令")
        );
        assert!(
            parse_args(&["migrate", "up"])
                .unwrap_err()
                .contains("status")
        );
        assert!(
            parse_args(&["token"])
                .unwrap_err()
                .contains("new|revoke|list")
        );
        assert!(
            parse_args(&["doctor", "extra"])
                .unwrap_err()
                .contains("多余")
        );
    }

    #[test]
    fn help_is_requested_explicitly() {
        assert_eq!(parse_args(&["--help"]).unwrap().command, Command::Help);
        assert_eq!(parse_args(&["-h"]).unwrap().command, Command::Help);
        assert!(USAGE.contains("wind-chalk"));
    }

    #[test]
    fn approve_flag_is_captured() {
        let cli = parse_args(&["serve", "--approve"]).unwrap();
        assert!(cli.common.approve);
    }
}
