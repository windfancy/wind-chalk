//! `serve` 子命令的装配流程（§10 M0）：
//! 解析配置 → 建目录 → 取单实例锁 → 主密钥 → 打开 DB → 迁移 → 修复 `interrupted` 运行
//! → 建通道写线程 → 装配状态 → 启动 Axum。

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use tokio::net::TcpListener;

use wc_agent::{DEFAULT_DELTA_CAPACITY, DeltaBus};
use wc_channel::{ChannelBus, ChannelWriter, DEFAULT_BUS_CAPACITY};
use wc_core::config::{
    BootstrapConfig, ResolvedServer, legacy_keys_present, resolve_server as resolve_core_server,
};
use wc_server::{AppState, router};
use wc_store::{Db, InstanceLock, Paths, SecretBox, SqliteStore, migrations, secret};

use crate::cli::{Common, TokenAction};
use crate::logging;

/// 由 CLI 选项解析主目录布局。
///
/// 优先级：CLI > 环境变量 > `config.json` > 默认。`config.json` 的 `home` 仅在 CLI/环境变量
/// 都没给主目录时生效（从默认位置 `~/.wind-chalk/config.json` 读引导配置）；`web_dir` 同理。
pub fn paths_for(common: &Common) -> wc_store::Result<Paths> {
    let env = |key: &str| std::env::var(key).ok();
    let mut home_override = common.home.clone();
    if home_override.is_none()
        && std::env::var("WIND_CHALK_HOME").is_err()
        && let Ok(default_paths) = Paths::resolve(None, None, &env)
        && let Ok(config) = read_config_file(&default_paths)
        && let Some(home) = config
            .home
            .as_deref()
            .map(str::trim)
            .filter(|home| !home.is_empty())
    {
        home_override = Some(PathBuf::from(home));
    }
    let base = Paths::resolve(home_override.as_deref(), common.web_dir.as_deref(), &env)?;
    // `config.json` 的 `web_dir`：仅当 CLI 与 `WIND_CHALK_WEB_DIR` 都没给时生效。
    if common.web_dir.is_none()
        && std::env::var("WIND_CHALK_WEB_DIR").is_err()
        && let Ok(config) = read_config_file(&base)
        && let Some(web_dir) = config
            .web_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
    {
        return Paths::resolve(
            home_override.as_deref(),
            Some(std::path::Path::new(web_dir)),
            &env,
        );
    }
    let mut paths = base;
    // 数据库路径：`--db` > `WIND_CHALK_DB` > `config.json` 的 `db_path` > 默认 `<home>/data/wind-chalk.db`。
    let db_override = common
        .db
        .clone()
        .or_else(|| {
            std::env::var("WIND_CHALK_DB")
                .ok()
                .filter(|path| !path.trim().is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            read_config_file(&paths)
                .ok()
                .and_then(|config| config.db_path)
                .map(|path| path.trim().to_string())
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .map(|path| {
                    // 相对路径相对主目录
                    if path.is_absolute() {
                        path
                    } else {
                        paths.home.join(path)
                    }
                })
        });
    if let Some(db_file) = db_override {
        paths.db_file = db_file;
    }
    Ok(paths)
}

/// 读取 `config.json`（不存在视为默认配置）。
pub fn read_config_file(paths: &Paths) -> anyhow::Result<BootstrapConfig> {
    if !paths.config_file.exists() {
        return Ok(BootstrapConfig::default());
    }
    let text = std::fs::read_to_string(&paths.config_file)
        .with_context(|| format!("读取 {} 失败", paths.config_file.display()))?;
    BootstrapConfig::from_json(&text)
        .map_err(|error| anyhow::anyhow!("{} 解析失败: {error}", paths.config_file.display()))
}

/// `config.json` 里出现的历史运行时键（启动告警用）。
pub fn legacy_keys_in_config(paths: &Paths) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(&paths.config_file) else {
        return Vec::new();
    };
    let Ok(raw) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    legacy_keys_present(&raw)
}

/// 解析生效的服务器配置（CLI > env > config > default）。
pub fn resolve_server(paths: &Paths, common: &Common) -> Result<ResolvedServer, String> {
    let config = match std::fs::read_to_string(&paths.config_file) {
        Ok(text) => BootstrapConfig::from_json(&text)?,
        Err(_) => BootstrapConfig::default(),
    };
    resolve_core_server(&common.overrides(), &|key| std::env::var(key).ok(), &config)
}

/// `migrate status`：打印当前库 schema 版本。
pub fn migrate_status(common: &Common) -> anyhow::Result<i64> {
    let paths = paths_for(common).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    paths
        .ensure()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let db = Db::open(&paths.db_file).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let version = db
        .run_sync(|conn| migrations::current_version(conn))
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    if version == 0 {
        println!(
            "（库尚未初始化：`serve` 或 `doctor` 会应用迁移到 v{}）",
            migrations::LATEST_VERSION
        );
    }
    Ok(version)
}

/// `token new|revoke|list`（G10 本地 API token）。
pub fn token_command(common: &Common, action: TokenAction) -> anyhow::Result<String> {
    let paths = paths_for(common).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    paths
        .ensure()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    match action {
        TokenAction::New => {
            let mut bytes = [0u8; 32];
            getrandom::getrandom(&mut bytes)
                .map_err(|error| anyhow::anyhow!("熵源不可用: {error}"))?;
            let token = hex::encode(bytes);
            wc_store::secret::write_private(&paths.api_token, token.as_bytes())
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            Ok(format!(
                "已写入 {}\n令牌（只显示这一次，请自行保存）: {token}",
                paths.api_token.display()
            ))
        }
        TokenAction::Revoke => {
            if paths.api_token.exists() {
                std::fs::remove_file(&paths.api_token)
                    .with_context(|| format!("删除 {} 失败", paths.api_token.display()))?;
                Ok("已吊销本机 API token".to_string())
            } else {
                Ok("当前没有 API token".to_string())
            }
        }
        TokenAction::List => {
            if paths.api_token.exists() {
                Ok(format!(
                    "API token: {}（存在，内容不显示）",
                    paths.api_token.display()
                ))
            } else {
                Ok("当前没有 API token（用 `wind-chalk token new` 生成）".to_string())
            }
        }
    }
}

/// `gc`：回收存储（删会话已不存在且超过 24h 的证据行 + 两个内容寻址目录的孤儿文件）。
pub fn gc_command(common: &Common) -> anyhow::Result<String> {
    let paths = paths_for(common).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    paths
        .ensure()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let db = Db::open(&paths.db_file).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    db.run_sync(migrations::apply)
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let store = SqliteStore::new(db);
    let cutoff_ms = wc_core::clock::now_ms().saturating_sub(24 * 3600 * 1000);
    let cutoff = wc_core::clock::format_ms(cutoff_ms);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建 tokio 运行时失败")?;
    let report = runtime
        .block_on(store.gc_storage(&paths.evidence_dir, &paths.files_dir, &cutoff))
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    // 0.2.0：记忆召回记录清理（保留 30 天 / 2000 行）+ 候选记忆 TTL 过期归档
    let recall_cutoff =
        wc_core::clock::format_ms(wc_core::clock::now_ms().saturating_sub(30 * 24 * 3600 * 1000));
    let recalls_trimmed = runtime
        .block_on(store.trim_memory_recalls(2000, &recall_cutoff))
        .unwrap_or(0);
    let candidate_ttl_days = runtime
        .block_on(store.setting_value("memory.candidate_ttl_days"))
        .ok()
        .and_then(|value| value.as_i64())
        .unwrap_or(30);
    let candidates_expired = match runtime.block_on(wc_server::memory::expire_candidates(
        &store,
        candidate_ttl_days,
    )) {
        Ok(count) => count,
        Err(error) => {
            tracing::warn!(%error.message, "过期候选记忆归档失败");
            0
        }
    };
    Ok(format!(
        "gc 完成：gc evidence_rows={} evidence_files={} attachment_files={} remaining_evidence={} cutoff={} memory_recalls_trimmed={} candidates_expired={}",
        report.evidence_rows_removed,
        report.evidence_files_removed,
        report.attachment_files_removed,
        runtime
            .block_on(store.all_evidence_shas())
            .map(|list| list.len())
            .unwrap_or(0),
        cutoff,
        recalls_trimmed,
        candidates_expired
    ))
}

/// `export --session <id> [--out <zip>]`：导出会话归档。
pub fn export_command(common: &Common) -> anyhow::Result<String> {
    let session_id = common
        .session
        .clone()
        .ok_or_else(|| anyhow::anyhow!("export 需要 --session <id>"))?;
    let paths = paths_for(common).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    paths
        .ensure()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let db = Db::open(&paths.db_file).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    db.run_sync(migrations::apply)
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let store = SqliteStore::new(db);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建 tokio 运行时失败")?;
    let bytes = runtime
        .block_on(wc_server::m3::build_export(&store, &paths, &session_id))
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let out = match &common.out {
        Some(path) => path.clone(),
        None => {
            std::fs::create_dir_all(&paths.exports_dir).ok();
            paths
                .exports_dir
                .join(format!("{session_id}-{}.zip", wc_core::clock::now_ms()))
        }
    };
    if let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).ok();
    }
    std::fs::write(&out, &bytes).with_context(|| format!("写入 {} 失败", out.display()))?;
    Ok(format!(
        "已导出 export bytes={} path={}",
        bytes.len(),
        out.display()
    ))
}

/// `import --file <zip>`：从导出 zip 恢复会话。
pub fn import_command(common: &Common) -> anyhow::Result<String> {
    let file = common
        .file
        .clone()
        .ok_or_else(|| anyhow::anyhow!("import 需要 --file <zip>"))?;
    let bytes = std::fs::read(&file).with_context(|| format!("读取 {} 失败", file.display()))?;
    let paths = paths_for(common).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    paths
        .ensure()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let db = Db::open(&paths.db_file).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    db.run_sync(migrations::apply)
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let store = SqliteStore::new(db);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建 tokio 运行时失败")?;
    let summary = runtime
        .block_on(wc_server::m3::import_export(&store, &bytes))
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    Ok(format!(
        "已导入 import session={} messages={} channel={} skipped={}",
        summary.session_id,
        summary.messages,
        summary.channel_messages,
        if summary.skipped_files.is_empty() {
            "none".to_string()
        } else {
            summary.skipped_files.join(",")
        }
    ))
}

/// `serve`：阻塞运行 HTTP 服务。
pub fn run(common: Common) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("创建 tokio 运行时失败")?;
    runtime.block_on(serve(common))
}

async fn serve(common: Common) -> anyhow::Result<()> {
    let paths = paths_for(&common).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    paths
        .ensure()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;

    let server = resolve_server(&paths, &common).map_err(|message| anyhow::anyhow!(message))?;

    // 日志级别优先级：CLI > WIND_CHALK_LOG_LEVEL > config.json 的 log_level > info。
    let level = common
        .log_level
        .clone()
        .or_else(|| std::env::var("WIND_CHALK_LOG_LEVEL").ok())
        .or_else(|| {
            read_config_file(&paths)
                .ok()
                .and_then(|config| config.log_level)
                .map(|level| level.trim().to_string())
                .filter(|level| !level.is_empty())
        })
        .unwrap_or_else(|| "info".to_string());
    let log_file = logging::log_file_path(&paths.logs_dir);
    logging::init(Some(&log_file), &level);
    tracing::info!(
        log_file = %log_file.display(),
        level = %level,
        "wind-chalk 启动：日志实时输出到终端并写入日志文件（wind-chalk logs --follow 可随时查看）"
    );

    for key in legacy_keys_in_config(&paths) {
        tracing::warn!(
            key = %key,
            "config.json 含历史运行时键：已忽略（运行时配置唯一事实源是 SQLite）"
        );
    }

    // 单实例锁：拿不到就退出（`E_LOCKED`）。
    let _lock = InstanceLock::acquire(&paths.lock_file)
        .map_err(|error| anyhow::anyhow!("{} ({})", error, error.code().as_str()))?;

    // 主密钥：不存在则生成（0600）；损坏则拒绝启动（`E_KEY_MISMATCH`）。
    let secret_key = secret::ensure_secret_key(&paths.secret_key)
        .map_err(|error| anyhow::anyhow!("{} ({})", error, error.code().as_str()))?;
    let secrets = SecretBox::new(&secret_key);
    let csrf_token = wc_server::state::derive_csrf_token_from_key(&secret_key);

    let db = Db::open(&paths.db_file).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let applied = db
        .run_sync(migrations::apply)
        .map_err(|error| anyhow::anyhow!("{} ({})", error, error.code().as_str()))?;
    if applied > 0 {
        tracing::info!(applied, "已应用数据库迁移");
    }

    let store = Arc::new(SqliteStore::new(db));
    // 重启修复：非终态 run/subagent/tool_call 标 interrupted，陈旧 active_run_id 清空（含 sessions.status）。
    match store.recover_interrupted_runs().await {
        Ok(repaired) if repaired > 0 => {
            tracing::warn!(repaired, "启动时清理陈旧 active_run_id 并标记残留运行为 interrupted");
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "启动修复残留运行记录失败"),
    }

    // 非回环绑定或 auth=required：需要登录。首次启动无账户时生成一次性 setup token（0600）。
    let auth_required = matches!(server.auth_mode, wc_core::config::AuthMode::Required)
        || !wc_core::config::is_loopback_host(&server.host);
    let mut fresh_setup_token: Option<String> = None;
    if auth_required && store.user_count().await.unwrap_or(0) == 0 {
        let token = if paths.setup_token.exists() {
            std::fs::read_to_string(&paths.setup_token)
                .unwrap_or_default()
                .trim()
                .to_string()
        } else {
            let mut bytes = [0u8; 16];
            getrandom::getrandom(&mut bytes)
                .map_err(|error| anyhow::anyhow!("熵源不可用: {error}"))?;
            let token = hex::encode(bytes);
            secret::write_private(&paths.setup_token, token.as_bytes())
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            token
        };
        fresh_setup_token = Some(token);
    }
    let bus = ChannelBus::new(DEFAULT_BUS_CAPACITY);
    let writer = ChannelWriter::spawn(store.clone(), bus.clone());
    let deltas = DeltaBus::new(DEFAULT_DELTA_CAPACITY);
    let state = Arc::new(AppState::new(
        server.clone(),
        paths.clone(),
        store,
        writer,
        bus,
        deltas,
        secrets,
        csrf_token,
    ));
    let app = router(state.clone());

    if let Some(token) = fresh_setup_token {
        println!(
            "  需要登录：首次设置请打开网页走 setup，或 POST /api/setup\n  一次性 setup 令牌（仅本次显示）: {token}\n  （也保存在 {}）",
            paths.setup_token.display()
        );
    }

    if !wc_core::config::is_loopback_host(&server.host)
        && state.allowed_hosts.iter().all(|host| {
            host.starts_with("127.0.0.1:")
                || host.starts_with("localhost:")
                || host.starts_with("[::1]:")
        })
    {
        tracing::warn!(
            bind = %server.bind_addr,
            "非回环绑定但未配置 server.allowed_hosts：非回环 Host 一律 403（M1 起还要求登录）"
        );
    }

    let listener = TcpListener::bind(&server.bind_addr)
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "绑定 {} 失败: {error}\n提示：用 --port <其他端口> 或设置 WIND_CHALK_PORT 换端口",
                server.bind_addr
            )
        })?;
    let actual = listener
        .local_addr()
        .map(|addr| addr.to_string())
        .unwrap_or_else(|_| server.bind_addr.clone());

    println!(
        "wind-chalk {} 已启动: http://{actual}  (home={}, db={})",
        crate::VERSION,
        paths.home.display(),
        paths.db_file.display()
    );
    if server.host == "0.0.0.0" || server.host == "::" {
        println!(
            "  注意：绑定的是通配地址，非回环访问需要配置 server.allowed_hosts（M1 起还要求登录）"
        );
    }

    let shutdown_state = state.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            // 先取消所有在跑 run，等它们 finalize 落库清 active_run_id，再关监听（最多等 10 秒）。
            let cancelled = shutdown_state.runs.cancel_all();
            tracing::info!(cancelled, "已取消在跑运行，等待收尾");
            for _ in 0..200 {
                if shutdown_state.runs.active_count() == 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            if shutdown_state.runs.active_count() > 0 {
                tracing::warn!(
                    remaining = shutdown_state.runs.active_count(),
                    "仍有运行未在 10 秒内收尾，强制标记 interrupted"
                );
                let _ = shutdown_state.store.recover_interrupted_runs().await;
            }
        })
        .await
        .map_err(|error| anyhow::anyhow!("服务异常退出: {error}"))?;

    println!("wind-chalk 已停止");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("收到退出信号，正在优雅关闭");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_config_file_yields_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::resolve(Some(dir.path()), None, &|_| None).unwrap();
        let config = read_config_file(&paths).unwrap();
        assert_eq!(config.server.port, 8888);
        assert!(legacy_keys_in_config(&paths).is_empty());
    }

    #[test]
    fn config_file_is_read_and_bad_json_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::resolve(Some(dir.path()), None, &|_| None).unwrap();
        std::fs::write(&paths.config_file, r#"{ "server": { "port": 8901 } }"#).unwrap();
        let config = read_config_file(&paths).unwrap();
        assert_eq!(config.server.port, 8901);

        std::fs::write(&paths.config_file, "{ broken").unwrap();
        let error = read_config_file(&paths).unwrap_err();
        assert!(error.to_string().contains("解析失败"), "{error}");
    }

    #[test]
    fn legacy_keys_are_surfaced_for_startup_warning() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::resolve(Some(dir.path()), None, &|_| None).unwrap();
        std::fs::write(
            &paths.config_file,
            r#"{ "compaction": { "percent": 80 }, "roles": {} }"#,
        )
        .unwrap();
        let keys = legacy_keys_in_config(&paths);
        assert!(keys.contains(&"compaction".to_string()), "{keys:?}");
        assert!(keys.contains(&"roles".to_string()), "{keys:?}");
    }

    #[test]
    fn token_new_list_revoke_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let common = Common {
            home: Some(dir.path().to_path_buf()),
            ..Common::default()
        };

        let listed = token_command(&common, TokenAction::List).unwrap();
        assert!(listed.contains("没有 API token"), "{listed}");

        let created = token_command(&common, TokenAction::New).unwrap();
        let token = created
            .lines()
            .last()
            .and_then(|line| line.rsplit_once(": "))
            .map(|(_, token)| token.trim().to_string())
            .expect("token line");
        assert_eq!(token.len(), 64, "32 字节 hex 应为 64 字符");
        assert!(token.chars().all(|ch| ch.is_ascii_hexdigit()));

        let listed = token_command(&common, TokenAction::List).unwrap();
        assert!(listed.contains("存在"), "{listed}");
        assert!(!listed.contains(&token), "list 不得回显明文 token");

        let revoked = token_command(&common, TokenAction::Revoke).unwrap();
        assert!(revoked.contains("已吊销"), "{revoked}");
        let listed = token_command(&common, TokenAction::List).unwrap();
        assert!(listed.contains("没有 API token"), "{listed}");
    }

    #[test]
    fn config_json_web_dir_is_honoured_and_cli_wins() {
        let dir = tempfile::tempdir().unwrap();
        let web = dir.path().join("custom-web");
        std::fs::create_dir_all(&web).unwrap();
        let config = serde_json::json!({ "web_dir": web.to_string_lossy() }).to_string();
        std::fs::write(dir.path().join("config.json"), config).unwrap();
        let paths = paths_for(&Common {
            home: Some(dir.path().to_path_buf()),
            ..Common::default()
        })
        .unwrap();
        assert_eq!(
            std::fs::canonicalize(&paths.web_dir).unwrap(),
            std::fs::canonicalize(&web).unwrap(),
            "config.json 的 web_dir 应生效"
        );
        let cli_web = dir.path().join("cli-web");
        std::fs::create_dir_all(&cli_web).unwrap();
        let paths = paths_for(&Common {
            home: Some(dir.path().to_path_buf()),
            web_dir: Some(cli_web.clone()),
            ..Common::default()
        })
        .unwrap();
        assert_eq!(
            std::fs::canonicalize(&paths.web_dir).unwrap(),
            std::fs::canonicalize(&cli_web).unwrap(),
            "CLI --web-dir 优先于 config.json"
        );
    }

    #[test]
    fn config_json_db_path_and_cli_db_override_are_honoured() {
        let dir = tempfile::tempdir().unwrap();
        let config = serde_json::json!({ "db_path": "custom/data.db" }).to_string();
        std::fs::write(dir.path().join("config.json"), config).unwrap();
        let paths = paths_for(&Common {
            home: Some(dir.path().to_path_buf()),
            ..Common::default()
        })
        .unwrap();
        assert_eq!(paths.db_file, dir.path().join("custom").join("data.db"));
        let cli_db = dir.path().join("cli.db");
        let paths = paths_for(&Common {
            home: Some(dir.path().to_path_buf()),
            db: Some(cli_db.clone()),
            ..Common::default()
        })
        .unwrap();
        assert_eq!(paths.db_file, cli_db, "CLI --db 优先于 config.json");
    }
}
