//! M3 的端到端接口：计划、证据、运行回放与导出归档。

use std::io::Write;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use wc_channel::ChannelStore;
use wc_core::{ApiError, ChannelFilter, ErrorCode};

use crate::api::resolve_session;
use crate::error::HttpError;
use crate::state::AppState;

/// `GET /api/sessions/{id}/plan`：最新计划 + 节点状态 + 验收/压缩历史。
pub async fn session_plan(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    resolve_session(&state, &session_id).await?;
    let plan = state
        .store
        .latest_plan_for_session(&session_id)
        .await
        .map_err(HttpError::from)?;
    let evaluations = state
        .store
        .evaluations_for_session(&session_id)
        .await
        .map_err(HttpError::from)?;
    let compactions = state
        .store
        .compactions_for_session(&session_id)
        .await
        .map_err(HttpError::from)?;
    let revisions = match &plan {
        Some(row) => state
            .store
            .list_plan_revisions(&row.id)
            .await
            .map_err(HttpError::from)?,
        None => Vec::new(),
    };
    Ok(Json(json!({
        "plan": plan,
        "evaluations": evaluations,
        "compactions": compactions,
        "revisions": revisions,
    })))
}

/// `GET /api/sessions/{id}/evidence`：证据列表（不含正文）。
pub async fn session_evidence(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    resolve_session(&state, &session_id).await?;
    let rows = state
        .store
        .evidence_for_session(&session_id)
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({ "evidence": rows })))
}

/// `GET /api/evidence/{id}/raw`：证据原文（文本类直接返回，二进制返回原字节）。
pub async fn evidence_raw(
    State(state): State<Arc<AppState>>,
    Path(evidence_id): Path<String>,
) -> Result<Response, HttpError> {
    let row = state
        .store
        .get_evidence(&evidence_id)
        .await
        .map_err(HttpError::from)?
        .ok_or_else(|| {
            HttpError(ApiError::new(
                ErrorCode::NotFound,
                format!("证据不存在: {evidence_id}"),
            ))
        })?;

    // 只允许读 `evidence/` 下的内容寻址文件（路径来自 DB，但再校验一次）。
    let relative = row.path.trim_start_matches('/');
    if !relative.starts_with("evidence/") || relative.contains("..") {
        return Err(HttpError(ApiError::new(
            ErrorCode::ScopeViolation,
            format!("证据路径不合法: {}", row.path),
        )));
    }
    let path = state.paths.data_dir.join(relative);
    let bytes = tokio::fs::read(&path).await.map_err(|error| {
        HttpError(ApiError::new(
            ErrorCode::Internal,
            format!("读取证据文件失败: {error}"),
        ))
    })?;
    let mime = row
        .mime
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let mut response = (StatusCode::OK, bytes).into_response();
    if let Ok(value) = header::HeaderValue::from_str(&mime) {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-cache"),
    );
    Ok(response)
}

/// `GET /api/runs/{id}/replay`：按通道日志回放一次运行（只读）。
pub async fn run_replay(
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
    let channel = state
        .store
        .read_after(&run.session_id, 0, &ChannelFilter::default(), 500)
        .await
        .map_err(|error| HttpError(ApiError::new(ErrorCode::Internal, error.to_string())))?;
    let channel: Vec<Value> = channel
        .into_iter()
        .filter(|message| message.run_id.as_deref() == Some(run_id.as_str()))
        .map(|message| serde_json::to_value(message).unwrap_or(Value::Null))
        .collect();
    let tool_calls = state
        .store
        .tool_calls_for_run(&run_id)
        .await
        .map_err(HttpError::from)?;
    let evidence = state
        .store
        .evidence_ids_for_run(&run_id)
        .await
        .map_err(HttpError::from)?;
    let evaluations = state
        .store
        .evaluations_for_session(&run.session_id)
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({
        "run": run,
        "channel": channel,
        "tool_calls": tool_calls,
        "evidence_ids": evidence,
        "evaluations": evaluations,
    })))
}

/// 导出归档里消息/通道事件的上限（从 500 提到 5000，避免大会话静默缺数据）。
pub const EXPORT_MESSAGE_LIMIT: usize = 5_000;
pub const EXPORT_CHANNEL_LIMIT: usize = 5_000;
/// 构建会话导出归档（HTTP 导出与 CLI `export` 共用，§6.2）。
pub async fn build_export(
    store: &wc_store::SqliteStore,
    paths: &wc_store::Paths,
    session_id: &str,
) -> Result<Vec<u8>, ApiError> {
    let session = store
        .get_session(session_id)
        .await
        .map_err(|error| error.to_api())?
        .ok_or_else(|| ApiError::new(ErrorCode::NotFound, format!("会话不存在: {session_id}")))?;
    let messages = store
        .history(session_id, EXPORT_MESSAGE_LIMIT)
        .await
        .map_err(|error| error.to_api())?;
    let channel = store
        .read_after(
            session_id,
            0,
            &ChannelFilter::default(),
            EXPORT_CHANNEL_LIMIT,
        )
        .await
        .map_err(|error| ApiError::new(ErrorCode::Internal, error.to_string()))?;
    let plan = store
        .latest_plan_for_session(session_id)
        .await
        .map_err(|error| error.to_api())?;
    let revisions = match &plan {
        Some(row) => store
            .list_plan_revisions(&row.id)
            .await
            .map_err(|error| error.to_api())?,
        None => Vec::new(),
    };
    let evidence = store
        .evidence_for_session(session_id)
        .await
        .map_err(|error| error.to_api())?;
    let evaluations = store
        .evaluations_for_session(session_id)
        .await
        .map_err(|error| error.to_api())?;
    let compactions = store
        .compactions_for_session(session_id)
        .await
        .map_err(|error| error.to_api())?;
    // 0.1.1：审核状态与验证历史随会话一起归档（reviews.json）。
    let findings = store
        .list_board_findings(session_id)
        .await
        .map_err(|error| error.to_api())?;
    let reviews = store
        .list_finding_reviews(session_id)
        .await
        .map_err(|error| error.to_api())?;
    let reviews_by_id: std::collections::HashMap<&str, &wc_store::FindingReview> = reviews
        .iter()
        .map(|review| (review.finding_id.as_str(), review))
        .collect();
    let review_records: Vec<Value> = findings
        .iter()
        .map(|finding| {
            let mut record = serde_json::to_value(finding).unwrap_or_else(|_| json!({}));
            if let (Some(map), Some(review)) = (
                record.as_object_mut(),
                reviews_by_id.get(finding.id.as_str()),
            ) && let Ok(Value::Object(review_map)) = serde_json::to_value(*review)
            {
                map.extend(review_map);
            }
            record
        })
        .collect();
    // M6：附件元数据（+ 小体积字节打包到 attachments/<sha256>）。
    let attachments = store
        .list_attachments(session_id)
        .await
        .map_err(|error| error.to_api())?;
    let mut attachment_files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut attachment_bytes_budget: usize = 8 * 1024 * 1024;
    for attachment in &attachments {
        let path = paths.files_dir.join(&attachment.sha256);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if bytes.len() <= attachment_bytes_budget {
            attachment_bytes_budget -= bytes.len();
            attachment_files.push((format!("attachments/{}", attachment.sha256), bytes));
        }
    }

    // transcript.md：按时间顺序把消息写成人类可读文本。
    let mut transcript = String::new();
    transcript.push_str(&format!("# 会话 {}\n\n", session.id));
    if let Some(title) = &session.title {
        transcript.push_str(&format!("标题：{title}\n\n"));
    }
    for row in &messages {
        let content = wc_agent::MessageContent::from_json(&row.content_json);
        transcript.push_str(&format!("## {} ({})\n\n", row.role, row.created_at));
        if !content.text.trim().is_empty() {
            transcript.push_str(content.text.trim());
            transcript.push_str("\n\n");
        }
        for call in &content.tool_calls {
            transcript.push_str(&format!(
                "- 工具调用 `{}` 参数：`{}`\n",
                call.name, call.arguments
            ));
        }
    }

    let mut channel_jsonl = String::new();
    for message in &channel {
        channel_jsonl.push_str(&serde_json::to_string(message).unwrap_or_default());
        channel_jsonl.push('\n');
    }

    // messages.json：结构化消息（供 `import` 恢复会话）。
    let messages_json = serde_json::to_value(
        messages
            .iter()
            .map(|row| {
                json!({
                    "role": row.role,
                    "content_json": row.content_json,
                    "provider": row.provider,
                    "model": row.model,
                    "agent_role": row.agent_role,
                })
            })
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| json!([]));

    let manifest = json!({
        "schema_version": wc_store::migrations::LATEST_VERSION,
        "exported_at": wc_core::clock::now_rfc3339(),
        "session": session,
        "counts": {
            "messages": messages.len(),
            "channel_messages": channel.len(),
            "evidence": evidence.len(),
            "evaluations": evaluations.len(),
            "compactions": compactions.len(),
            "plan_nodes": plan.as_ref().map(|plan| plan.nodes.len()).unwrap_or(0),
            "attachments": attachments.len(),
            "attachment_files": attachment_files.len(),
            "findings": findings.len(),
            "finding_reviews": reviews.len(),
        },
        "files": [
            "manifest.json",
            "transcript.md",
            "messages.json",
            "plan.json",
            "channel.jsonl",
            "evaluations.json",
            "attachments.json",
            "reviews.json"
        ],
    });

    let mut files: Vec<(&str, Vec<u8>)> = vec![
        ("manifest.json", pretty(&manifest)),
        ("transcript.md", transcript.into_bytes()),
        ("messages.json", pretty(&messages_json)),
        (
            "plan.json",
            pretty(&json!({
                "plan": plan,
                "evaluations": evaluations,
                "compactions": compactions,
                "evidence": evidence,
                "revisions": revisions,
            })),
        ),
        ("channel.jsonl", channel_jsonl.into_bytes()),
        ("evaluations.json", pretty(&json!(evaluations))),
        ("attachments.json", pretty(&json!(attachments))),
        ("reviews.json", pretty(&json!(review_records))),
    ];
    for (name, bytes) in &attachment_files {
        files.push((name.as_str(), bytes.clone()));
    }
    build_zip(&files)
        .map_err(|error| ApiError::new(ErrorCode::Internal, format!("构建导出归档失败: {error}")))
}

/// `POST /api/sessions/{id}/export`：打包导出（manifest + transcript + messages + plan + channel + evidence 清单）。
pub async fn export_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Response, HttpError> {
    let bytes = build_export(&state.store, &state.paths, &session_id).await?;
    // 同时在 data/exports 下落一份（§6.2）。
    let file_name = format!("{}-{}.zip", session_id, wc_core::clock::now_ms());
    tokio::fs::create_dir_all(&state.paths.exports_dir)
        .await
        .ok();
    let saved = state.paths.exports_dir.join(&file_name);
    let _ = tokio::fs::write(&saved, &bytes).await;

    let mut response = (StatusCode::OK, bytes).into_response();
    if let Ok(value) =
        header::HeaderValue::from_str(&format!("attachment; filename=\"{file_name}\""))
    {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/zip"),
    );
    Ok(response)
}

/// `import` 的结果摘要。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ImportSummary {
    pub session_id: String,
    pub messages: usize,
    pub channel_messages: usize,
    /// 未导入的文件（只做提示）
    pub skipped_files: Vec<String>,
}

/// 从导出 zip 恢复一个会话（新 id 或沿用空闲的原 id）：manifest + messages.json + channel.jsonl。
///
/// 计划/评估/证据/附件不重建（它们依赖原运行与证据库），会在 `skipped_files` 里说明。
pub async fn import_export(
    store: &wc_store::SqliteStore,
    zip_bytes: &[u8],
) -> Result<ImportSummary, ApiError> {
    let cursor = std::io::Cursor::new(zip_bytes);
    let mut archive = zip::ZipArchive::new(cursor).map_err(|error| {
        ApiError::new(
            ErrorCode::Validation,
            format!("不是合法的 zip 归档: {error}"),
        )
    })?;
    let mut read_entry = |name: &str| -> Option<String> {
        let mut file = archive.by_name(name).ok()?;
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text).ok()?;
        Some(text)
    };
    let manifest_text = read_entry("manifest.json").ok_or_else(|| {
        ApiError::new(
            ErrorCode::Validation,
            "导出包里缺少 manifest.json".to_string(),
        )
    })?;
    let manifest: Value = serde_json::from_str(&manifest_text).map_err(|error| {
        ApiError::new(
            ErrorCode::Validation,
            format!("manifest.json 不是合法 JSON: {error}"),
        )
    })?;
    let old_session = &manifest["session"];
    let old_id = old_session["id"].as_str().unwrap_or("").to_string();
    let old_title = old_session["title"].as_str().unwrap_or("导入的会话");
    let cwd = old_session["cwd"]
        .as_str()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty() && std::path::Path::new(cwd).is_dir())
        .map(str::to_string);
    let exists = !old_id.is_empty() && store.get_session(&old_id).await.ok().flatten().is_some();
    let session_id = if !old_id.is_empty() && !exists {
        old_id
    } else {
        wc_core::ids::new_id("s")
    };
    store
        .create_session(
            &session_id,
            Some(&format!("{old_title}（导入）")),
            cwd.as_deref(),
        )
        .await
        .map_err(|error| error.to_api())?;

    let mut message_count = 0usize;
    if let Some(text) = read_entry("messages.json")
        && let Ok(items) = serde_json::from_str::<Vec<Value>>(&text)
    {
        for item in items {
            let role = item["role"].as_str().unwrap_or("user");
            let content_json = item["content_json"].as_str().unwrap_or("{\"text\":\"\"}");
            let agent_role = item["agent_role"].as_str();
            store
                .append_message(
                    &session_id,
                    None,
                    role,
                    content_json,
                    None,
                    None,
                    agent_role,
                )
                .await
                .map_err(|error| error.to_api())?;
            message_count += 1;
        }
    }

    let mut channel_items = Vec::new();
    if let Some(text) = read_entry("channel.jsonl") {
        for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
            let Ok(message) = serde_json::from_str::<wc_core::ChannelMessage>(line) else {
                continue;
            };
            let mut item = wc_core::NewChannelMessage::new(
                &session_id,
                message.channel,
                message.kind,
                message.actor,
                message.payload,
            );
            // 导入的通道消息不保留旧 run_id（runs 表没有对应行，留着会让回放断链）
            item.run_id = None;
            item.task_id = message.task_id;
            item.corr_id = message.corr_id;
            channel_items.push(item);
        }
    }
    let channel_messages = if channel_items.is_empty() {
        0
    } else {
        store
            .append_batch(channel_items)
            .await
            .map(|saved| saved.len())
            .map_err(|error| ApiError::new(ErrorCode::Internal, error.to_string()))?
    };

    Ok(ImportSummary {
        session_id,
        messages: message_count,
        channel_messages,
        skipped_files: vec![
            "plan.json".to_string(),
            "evaluations.json".to_string(),
            "attachments.json".to_string(),
            "reviews.json".to_string(),
            "runs".to_string(),
        ],
    })
}
/// `GET /api/exports/{name}`：下载已落盘的导出包。
pub async fn download_export(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Response, HttpError> {
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(HttpError(ApiError::new(
            ErrorCode::ScopeViolation,
            "导出文件名不合法",
        )));
    }
    let path = state.paths.exports_dir.join(&name);
    let bytes = tokio::fs::read(&path).await.map_err(|_| {
        HttpError(ApiError::new(
            ErrorCode::NotFound,
            format!("导出文件不存在: {name}"),
        ))
    })?;
    let mut response = (StatusCode::OK, bytes).into_response();
    if let Ok(value) = header::HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/zip"),
    );
    Ok(response)
}

/// `GET /api/sessions/{id}/compactions`（诊断用；也在 `/plan` 里返回）。
pub async fn session_compactions(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    resolve_session(&state, &session_id).await?;
    let compactions = state
        .store
        .compactions_for_session(&session_id)
        .await
        .map_err(HttpError::from)?;
    Ok(Json(json!({ "compactions": compactions })))
}

fn pretty(value: &Value) -> Vec<u8> {
    serde_json::to_vec_pretty(value).unwrap_or_else(|_| b"{}".to_vec())
}

fn build_zip(files: &[(&str, Vec<u8>)]) -> std::result::Result<Vec<u8>, String> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in files {
            writer
                .start_file(*name, options)
                .map_err(|error| error.to_string())?;
            writer.write_all(bytes).map_err(|error| error.to_string())?;
        }
        writer.finish().map_err(|error| error.to_string())?;
    }
    Ok(cursor.into_inner())
}
