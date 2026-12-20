//! `wind-chalk`：本地 Web 多模型任务智能体（单二进制 + 零构建前端 + SQLite）。
//!
//! 本文件是二进制与集成测试共用的库入口：CLI 解析、日志、doctor、serve 装配。

pub mod cli;
pub mod doctor;
pub mod logging;
pub mod logs;
pub mod serve;

/// 编译期版本号。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 解析参数并执行；返回进程退出码。
pub fn run(args: &[String]) -> anyhow::Result<std::process::ExitCode> {
    let cli = match cli::parse(args) {
        Ok(cli) => cli,
        Err(message) => {
            eprintln!("参数错误: {message}\n");
            eprintln!("{}", cli::USAGE);
            return Ok(std::process::ExitCode::from(2));
        }
    };

    match cli.command {
        cli::Command::Help => {
            println!("{}", cli::USAGE);
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::Command::Version => {
            println!("wind-chalk {}", VERSION);
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::Command::Doctor => {
            let report = doctor::run(&cli.common)?;
            report.print();
            Ok(if report.failed() {
                std::process::ExitCode::from(1)
            } else {
                std::process::ExitCode::SUCCESS
            })
        }
        cli::Command::MigrateStatus => {
            let version = serve::migrate_status(&cli.common)?;
            println!("schema_version={version}");
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::Command::Token(action) => {
            let message = serve::token_command(&cli.common, action)?;
            println!("{message}");
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::Command::Gc => {
            let message = serve::gc_command(&cli.common)?;
            println!("{message}");
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::Command::Export => {
            let message = serve::export_command(&cli.common)?;
            println!("{message}");
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::Command::Import => {
            let message = serve::import_command(&cli.common)?;
            println!("{message}");
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::Command::Logs => {
            logs::run(&cli.common)?;
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::Command::Serve => {
            serve::run(cli.common)?;
            Ok(std::process::ExitCode::SUCCESS)
        }
    }
}
