//! `wind-chalk doctor`：自检（G8 / §10.0）。
//!
//! 逐项 PASS / WARN / FAIL，`FAIL` 时进程退出码非零；输出只包含路径与状态，不含密钥。

use std::net::TcpListener;

use crate::cli::Common;
use crate::serve;

/// 单项状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Warn,
    Fail,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

/// 单项检查结果。
#[derive(Debug, Clone)]
pub struct Check {
    pub name: &'static str,
    pub status: Status,
    pub detail: String,
}

/// 自检报告。
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub checks: Vec<Check>,
}

impl Report {
    fn push(&mut self, name: &'static str, status: Status, detail: impl Into<String>) {
        self.checks.push(Check {
            name,
            status,
            detail: detail.into(),
        });
    }

    /// 是否存在 FAIL 项。
    pub fn failed(&self) -> bool {
        self.checks.iter().any(|check| check.status == Status::Fail)
    }

    /// 是否存在 WARN 项。
    pub fn warned(&self) -> bool {
        self.checks.iter().any(|check| check.status == Status::Warn)
    }

    /// 打印到 stdout（人类可读 + 可 grep）。
    pub fn print(&self) {
        for check in &self.checks {
            println!(
                "[{}] {:<22} {}",
                check.status.label(),
                check.name,
                check.detail
            );
        }
        let pass = self
            .checks
            .iter()
            .filter(|c| c.status == Status::Pass)
            .count();
        let warn = self
            .checks
            .iter()
            .filter(|c| c.status == Status::Warn)
            .count();
        let fail = self
            .checks
            .iter()
            .filter(|c| c.status == Status::Fail)
            .count();
        println!("-- {pass} passed, {warn} warnings, {fail} failures");
    }

    /// 取某项检查（测试断言用）。
    pub fn get(&self, name: &str) -> Option<&Check> {
        self.checks.iter().find(|check| check.name == name)
    }
}

/// 执行全部检查。
pub fn run(common: &Common) -> anyhow::Result<Report> {
    let mut report = Report::default();

    // 1) 主目录
    let paths = match serve::paths_for(common) {
        Ok(paths) => paths,
        Err(error) => {
            report.push("home", Status::Fail, error.to_string());
            return Ok(report);
        }
    };
    match paths.ensure() {
        Ok(()) => {
            if paths.home_writable() {
                report.push("home", Status::Pass, paths.home.display().to_string());
            } else {
                report.push(
                    "home",
                    Status::Fail,
                    format!("{} 不可写", paths.home.display()),
                );
            }
        }
        Err(error) => report.push("home", Status::Fail, error.to_string()),
    }

    // 2) 主密钥
    if paths.secret_key.exists() {
        match wc_store::secret::read_secret_key(&paths.secret_key) {
            Ok(_) => report.push("secret_key", Status::Pass, "32 字节主密钥可读".to_string()),
            Err(error) => report.push("secret_key", Status::Fail, error.to_string()),
        }
    } else {
        report.push(
            "secret_key",
            Status::Warn,
            format!(
                "{} 尚不存在（首次 serve 时生成）",
                paths.secret_key.display()
            ),
        );
    }

    // 3) 数据库与迁移（只读体检：绝不写库，只读比对 schema 版本）
    match wc_store::Db::open(&paths.db_file) {
        Ok(db) => {
            let expected = wc_store::migrations::LATEST_VERSION;
            match db.run_sync(|conn| wc_store::migrations::current_version(conn)) {
                Ok(version) if version == expected => report.push(
                    "database",
                    Status::Pass,
                    format!(
                        "{} (schema v{version}, 期望 v{expected})",
                        paths.db_file.display()
                    ),
                ),
                Ok(0) => report.push(
                    "database",
                    Status::Warn,
                    format!(
                        "{} 尚未初始化（schema v0）；首次运行 serve 会自动迁移到 v{expected}",
                        paths.db_file.display()
                    ),
                ),
                Ok(version) => report.push(
                    "database",
                    Status::Fail,
                    format!(
                        "{} schema v{version} 与程序期望的 v{expected} 不一致；请先运行服务或迁移命令升级",
                        paths.db_file.display()
                    ),
                ),
                Err(error) => report.push("database", Status::Fail, error.to_string()),
            }
        }
        Err(error) => report.push("database", Status::Fail, error.to_string()),
    }

    // 4) 单实例锁
    match wc_store::InstanceLock::acquire(&paths.lock_file) {
        Ok(_lock) => report.push("instance_lock", Status::Pass, "未被占用".to_string()),
        Err(error) => report.push(
            "instance_lock",
            Status::Warn,
            format!("{error}（已有实例在运行，或上一次未清理）"),
        ),
    }

    // 5) 绑定地址与 Host 白名单
    match serve::resolve_server(&paths, common) {
        Ok(server) => {
            let loopback = wc_core::config::is_loopback_host(&server.host);
            if loopback {
                report.push(
                    "bind",
                    Status::Pass,
                    format!(
                        "{}（回环：免登录）；来源={}",
                        server.bind_addr,
                        server.host_source.as_str()
                    ),
                );
            } else if server.allowed_hosts.is_empty() {
                report.push(
                    "bind",
                    Status::Warn,
                    format!(
                        "{}（非回环，未配置 server.allowed_hosts → 非回环 Host 一律 403）",
                        server.bind_addr
                    ),
                );
            } else {
                report.push(
                    "bind",
                    Status::Pass,
                    format!(
                        "{}（非回环，allowed_hosts={}）",
                        server.bind_addr,
                        server.allowed_hosts.join(",")
                    ),
                );
            }

            // 6) 端口可用性
            match TcpListener::bind(&server.bind_addr) {
                Ok(_listener) => {
                    report.push("port", Status::Pass, format!("{} 可绑定", server.bind_addr))
                }
                Err(error) => report.push(
                    "port",
                    Status::Warn,
                    format!("{} 无法绑定: {error}（用 --port 换一个）", server.bind_addr),
                ),
            }
        }
        Err(message) => report.push("bind", Status::Fail, message),
    }

    // 7) 静态资源（磁盘优先；没有就用编译期内嵌的 web/，M7）
    let index = paths.web_dir.join("index.html");
    if index.is_file() {
        report.push("web_dir", Status::Pass, paths.web_dir.display().to_string());
    } else if wc_server::assets::contains("/") {
        report.push(
            "web_dir",
            Status::Pass,
            format!(
                "{} 未找到，使用编译期内嵌前端（{} 个文件）",
                paths.web_dir.display(),
                wc_server::assets::names().len()
            ),
        );
    } else {
        report.push(
            "web_dir",
            Status::Warn,
            format!(
                "{} 缺少 index.html（用 --web-dir 指定前端目录）",
                paths.web_dir.display()
            ),
        );
    }

    // 8) config.json（语法 + 历史运行时键）
    match serve::read_config_file(&paths) {
        Ok(config) => {
            let legacy = serve::legacy_keys_in_config(&paths);
            if legacy.is_empty() {
                report.push(
                    "config",
                    Status::Pass,
                    format!(
                        "{}（auth={}）",
                        paths.config_file.display(),
                        config.auth.as_deref().unwrap_or("auto")
                    ),
                );
            } else {
                report.push(
                    "config",
                    Status::Warn,
                    format!("含历史运行时键（会被忽略）: {}", legacy.join(",")),
                );
            }
        }
        Err(error) => report.push("config", Status::Fail, error.to_string()),
    }

    // 9) 项目目录信任（M6：未信任的项目配置不加载 mcp.json / cli-tools.json / skills / prompt-templates）
    match wc_store::Db::open(&paths.db_file) {
        Ok(db) => {
            let cwds: Vec<String> = db
                .run_sync(|conn| {
                    let mut statement = conn.prepare(
                        "SELECT DISTINCT cwd FROM sessions WHERE cwd IS NOT NULL AND cwd != ''",
                    )?;
                    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                    let mut list = Vec::new();
                    for row in rows {
                        list.push(row?);
                    }
                    Ok(list)
                })
                .unwrap_or_default();
            let mut with_config = 0usize;
            let mut untrusted: Vec<String> = Vec::new();
            for cwd in &cwds {
                let dir = std::path::Path::new(cwd);
                if !dir.is_dir() || !wc_server::trust::has_project_config(dir) {
                    continue;
                }
                with_config += 1;
                if !wc_server::trust::is_project_trusted(&paths, dir) {
                    untrusted.push(cwd.clone());
                }
            }
            if untrusted.is_empty() {
                report.push(
                    "project_trust",
                    Status::Pass,
                    format!("{with_config} 个项目目录带 .wind-chalk 配置（均已信任或无需信任）"),
                );
            } else {
                report.push(
                    "project_trust",
                    Status::Warn,
                    format!(
                        "未信任的项目配置（不加载 mcp.json/cli-tools.json/skills/prompt-templates）: {}；用 UI「信任此目录」或 PUT /api/trust",
                        untrusted.join(", ")
                    ),
                );
            }
        }
        Err(error) => report.push("project_trust", Status::Warn, error.to_string()),
    }

    // 9.5) 运行时配置体检（0.2.0）：坏规则 / 非法范围 / 悬空绑定 / 关键角色缺失
    match wc_store::Db::open(&paths.db_file) {
        Ok(db) => {
            let version = db
                .run_sync(|conn| wc_store::migrations::current_version(conn))
                .unwrap_or(0);
            if version != wc_store::migrations::LATEST_VERSION {
                report.push(
                    "config_issues",
                    Status::Warn,
                    format!(
                        "数据库 schema v{version} 不是最新 v{}，跳过运行时配置体检（请先升级）",
                        wc_store::migrations::LATEST_VERSION
                    ),
                );
                return Ok(report);
            }
            let store = wc_store::SqliteStore::new(db);
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => {
                    let issues = runtime.block_on(async {
                        let snapshot = store.settings_snapshot().await.unwrap_or_default();
                        let settings: std::collections::HashMap<String, serde_json::Value> =
                            snapshot
                                .into_iter()
                                .map(|(key, value, _)| (key, value))
                                .collect();
                        let profiles = store.list_profiles().await.unwrap_or_default();
                        let bindings = store.list_role_bindings().await.unwrap_or_default();
                        let active = store.active_profile_name().await.ok().flatten();
                        wc_server::config_check::config_issues(
                            &settings,
                            &profiles,
                            &bindings,
                            active.as_deref(),
                        )
                    });
                    if issues.is_empty() {
                        report.push(
                            "config_issues",
                            Status::Pass,
                            "运行时配置无异常".to_string(),
                        );
                    } else {
                        let detail = issues
                            .iter()
                            .map(|issue| {
                                format!(
                                    "[{}] {}: {}",
                                    issue["level"].as_str().unwrap_or("warning"),
                                    issue["key"].as_str().unwrap_or("?"),
                                    issue["message"].as_str().unwrap_or("")
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("; ");
                        report.push("config_issues", Status::Warn, detail);
                    }
                }
                Err(error) => report.push(
                    "config_issues",
                    Status::Warn,
                    format!("创建运行时失败: {error}"),
                ),
            }
        }
        Err(error) => report.push("config_issues", Status::Warn, error.to_string()),
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn common_for(dir: &std::path::Path) -> Common {
        Common {
            home: Some(dir.to_path_buf()),
            ..Common::default()
        }
    }

    #[test]
    fn fresh_home_reports_pass_with_expected_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let report = run(&common_for(dir.path())).unwrap();
        assert!(!report.failed(), "{:?}", report.checks);
        assert_eq!(report.get("home").unwrap().status, Status::Pass);
        // 只读体检不会写库迁移：空库报告 Warn 而不是擅自建表
        assert_eq!(report.get("database").unwrap().status, Status::Warn);
        // 首次启动前密钥还没生成：WARN 而不是 FAIL
        assert_eq!(report.get("secret_key").unwrap().status, Status::Warn);
        // 仓库根有 web/ 时是 PASS，否则 WARN；两者都不算失败
        assert!(matches!(
            report.get("web_dir").unwrap().status,
            Status::Pass | Status::Warn
        ));
    }

    #[test]
    fn corrupted_secret_key_is_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let common = common_for(dir.path());
        let paths = serve::paths_for(&common).unwrap();
        paths.ensure().unwrap();
        std::fs::write(&paths.secret_key, b"short").unwrap();

        let report = run(&common).unwrap();
        assert!(report.failed());
        assert_eq!(report.get("secret_key").unwrap().status, Status::Fail);
    }

    #[test]
    fn untrusted_project_config_is_reported_until_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let common = common_for(dir.path());
        let paths = serve::paths_for(&common).unwrap();
        paths.ensure().unwrap();
        let project = dir.path().join("proj");
        std::fs::create_dir_all(project.join(".wind-chalk").join("skills").join("demo")).unwrap();
        std::fs::write(
            project
                .join(".wind-chalk")
                .join("skills")
                .join("demo")
                .join("SKILL.md"),
            "---\ndescription: demo\n---\n正文",
        )
        .unwrap();
        // 建一个使用该目录的会话记录
        {
            let db = wc_store::Db::open(&paths.db_file).unwrap();
            let cwd = project.to_string_lossy().replace('\'', "''");
            db.run_sync(move |conn| {
                wc_store::migrations::apply(conn)?;
                let sql = format!(
                    "INSERT INTO sessions(id, title, cwd, status, created_at, updated_at) VALUES ('s_doc', 'doc', '{cwd}', 'active', '2026-12-20T00:00:00.000Z', '2026-12-20T00:00:00.000Z')"
                );
                conn.execute(&sql, [])
                    .map_err(|error| wc_store::StoreError::Sqlite(error.to_string()))?;
                Ok(())
            })
            .unwrap();
        }
        let report = run(&common).unwrap();
        let trust = report
            .get("project_trust")
            .expect("应有 project_trust 检查");
        assert_eq!(trust.status, Status::Warn, "{}", trust.detail);
        assert!(trust.detail.contains("未信任"), "{}", trust.detail);

        wc_server::trust::approve(&paths, &project).unwrap();
        let report = run(&common).unwrap();
        assert_eq!(report.get("project_trust").unwrap().status, Status::Pass);
    }

    #[test]
    fn legacy_runtime_keys_in_config_are_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let common = common_for(dir.path());
        let paths = serve::paths_for(&common).unwrap();
        paths.ensure().unwrap();
        std::fs::write(
            &paths.config_file,
            r#"{ "server": { "port": 8888 }, "roles": { "executor": { "profile": "x" } } }"#,
        )
        .unwrap();

        let report = run(&common).unwrap();
        assert_eq!(report.get("config").unwrap().status, Status::Warn);
        assert!(report.get("config").unwrap().detail.contains("roles"));
    }

    #[test]
    fn non_loopback_bind_without_allowed_hosts_warns() {
        let dir = tempfile::tempdir().unwrap();
        let common = Common {
            home: Some(dir.path().to_path_buf()),
            host: Some("0.0.0.0".into()),
            port: Some(39321),
            ..Common::default()
        };
        let report = run(&common).unwrap();
        assert_eq!(report.get("bind").unwrap().status, Status::Warn);
    }
}
