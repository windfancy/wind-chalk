//! 由 `api.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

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
