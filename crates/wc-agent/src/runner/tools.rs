//! 由 `runner.rs` 拆分（纯搬家，无逻辑改动）。

use super::*;

/// 工具执行后的循环信号。
pub(super) enum ToolSignal {
    Continue,
    Pause { signature: String },
    Fail { signature: String },
}

pub(super) async fn run_tool(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    call: &wc_llm::ToolCall,
) -> ToolSignal {
    // 子代理编排工具由 agent 拦截（通过服务层回调执行）。
    if let Some(signal) = handle_subagent_tool(spec, messages, call).await {
        return signal;
    }
    // 任务白板工具由 agent 直接拦截（会话级协调工具，不经风险门）。
    if let Some(signal) = handle_board_tool(spec, messages, call).await {
        return signal;
    }
    let risk = spec.tools.risk_of(&call.name).unwrap_or(RiskLevel::Medium);
    publish(
        spec,
        Channel::Execution,
        "tool.call",
        "execution_manager",
        json!({
            "tool_call_id": call.id,
            "tool_name": call.name,
            "args_digest": digest_args(&call.arguments),
            "risk": risk.as_str(),
        }),
    );

    let parsed: Result<Value, _> = if call.arguments.trim().is_empty() {
        Ok(json!({}))
    } else {
        serde_json::from_str(&call.arguments)
    };
    let workdir_text = spec.workdir.to_string_lossy().to_string();

    let outcome = match parsed {
        Err(error) => ToolOutcome::failed(
            ErrorCode::ToolArgs,
            format!(
                "工具参数不是合法 JSON（{error}）: {}",
                truncate_text(&call.arguments, 200)
            ),
        ),
        Ok(args) if call.name == ASK_QUESTION_TOOL => ask_user(spec, call, &args).await,
        Ok(args) => match gate_check(spec, call, risk, &args, &workdir_text).await {
            Some(denied) => denied,
            None => {
                let ctx = ToolContext::new(&spec.workdir)
                    .with_timeout(spec.tool_timeout)
                    .with_cancel(spec.cancel.clone())
                    .with_env_opt(spec.env.clone());
                spec.tools.call(&call.name, &ctx, args).await
            }
        },
    };

    let _ = spec
        .store
        .record_tool_call(ToolCallRecord {
            id: call.id.clone(),
            session_id: spec.session_id.clone(),
            run_id: Some(spec.run_id.clone()),
            tool_name: call.name.clone(),
            args_json: call.arguments.clone(),
            risk: risk.as_str().to_string(),
            status: outcome.status.as_str().to_string(),
            duration_ms: Some(outcome.duration_ms as i64),
        })
        .await;

    // 0.1.1 A6：执行错误 / 文档摘要属过程流水，发通道事件，不进关键情报共享。
    if outcome.status != wc_tools::ToolStatus::Ok {
        board_event(
            spec,
            "execution_error",
            None,
            format!(
                "工具 {} 执行失败（{}）：{}",
                call.name,
                outcome.status.as_str(),
                truncate_text(outcome.output.trim(), 600)
            ),
            "executor",
        );
    } else if matches!(call.name.as_str(), "read" | "write" | "edit") {
        let args_value: Value = serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
        let path = args_value
            .get("path")
            .or_else(|| args_value.get("file_path"))
            .and_then(|v| v.as_str())
            .unwrap_or("(未知路径)");
        let detail = if call.name == "write" || call.name == "edit" {
            let bytes = args_value
                .get("content")
                .or_else(|| args_value.get("new_string"))
                .and_then(|v| v.as_str())
                .map(|text| text.len())
                .unwrap_or(0);
            format!(
                "写入/修改 {} 字节；摘要：{}",
                bytes,
                truncate_text(&outcome.output.trim().replace('\n', " "), 160)
            )
        } else {
            format!(
                "读取 {} 字节；摘要：{}",
                outcome.output.len(),
                truncate_text(&outcome.output.trim().replace('\n', " "), 160)
            )
        };
        board_event(
            spec,
            "document",
            None,
            format!("文档 {}（{}）：{}", path, call.name, detail),
            "executor",
        );
    }

    // 工具结果要回给模型：digest（可选）→ 不可信边界包裹（记下 nonce）。
    let mut tool_text = outcome.output.clone();
    if let Some(roles) = spec.roles.clone() {
        let digest = crate::digest::maybe_digest(Some(&roles), &spec.digest, &outcome.output).await;
        if digest.used_digest {
            tool_text = digest.text.clone();
            if let Some(stats) = &digest.stats {
                record_call(spec, stats, None).await;
            }
        }
    }
    // 超过内联上限：先截断正文（保留边界标记完整，不让截断把非可信标记撕成两半）。
    let exceeds_inline = outcome.output.len() > spec.inline_output_bytes;
    if exceeds_inline {
        let mut cut = spec.inline_output_bytes.min(tool_text.len());
        while cut > 0 && !tool_text.is_char_boundary(cut) {
            cut -= 1;
        }
        tool_text.truncate(cut);
    }
    let boundary_nonce = if spec.boundary_wrap {
        let wrapped = wc_tools::wrap_untrusted(&call.name, &tool_text);
        tool_text = wrapped.text;
        Some(wrapped.nonce)
    } else {
        None
    };

    // 工具原始输出落证据库：服务层默认开；输出超过内联上限时也强制落证据（可回读）。
    // 写库前先脱敏（sk-…/Bearer/…）；同时把本次边界 nonce 写进 meta 便于对账。
    let should_save_evidence =
        (spec.tool_evidence || exceeds_inline) && outcome.status != ToolStatus::Denied;
    let mut evidence_id: Option<String> = None;
    if should_save_evidence {
        let scrubbed = wc_core::redact::scrub_secrets(&outcome.output);
        match spec
            .store
            .save_evidence(SaveEvidence {
                session_id: spec.session_id.clone(),
                run_id: Some(spec.run_id.clone()),
                tool_call_id: Some(call.id.clone()),
                kind: "tool_output".to_string(),
                bytes: scrubbed.into_bytes(),
                mime: Some("text/plain".to_string()),
                meta_json: Some(
                    json!({
                        "tool_name": call.name,
                        "status": outcome.status.as_str(),
                        "truncated": outcome.truncated,
                        "boundary_nonce": boundary_nonce,
                    })
                    .to_string(),
                ),
            })
            .await
        {
            Ok(saved) => {
                let _ = spec.store.attach_tool_evidence(&call.id, &saved.id).await;
                evidence_id = Some(saved.id);
            }
            Err(error) => tracing::warn!(%error, "工具输出证据落盘失败"),
        }
    }

    publish(
        spec,
        Channel::Execution,
        "tool.result",
        "execution_manager",
        json!({
            "tool_call_id": call.id,
            "tool_name": call.name,
            "status": outcome.status.as_str(),
            "summary": truncate_text(&outcome.output, 400),
            "truncated": outcome.truncated,
            "duration_ms": outcome.duration_ms,
            "error_code": outcome.error_code.map(|code| code.as_str()),
            "evidence_id": evidence_id,
            "boundary_nonce": boundary_nonce,
        }),
    );

    // 超过内联上限：在（已包裹的）工具结果之后追加提示：完整输出已存证据，可回读。
    // 提示是系统文本，放在边界结束标记之后。
    if exceeds_inline {
        let hint = match &evidence_id {
            Some(id) => format!(
                "\n…（输出 {} 字节，超过内联上限 {} 字节；完整内容已存证据 {id}，可用 /api/evidence/{id}/raw 回读）",
                outcome.output.len(),
                spec.inline_output_bytes
            ),
            None => format!(
                "\n…（输出 {} 字节，超过内联上限 {} 字节；证据保存失败，内容已截断）",
                outcome.output.len(),
                spec.inline_output_bytes
            ),
        };
        tool_text.push_str(&hint);
    }

    let content = MessageContent::tool_result(&call.id, &tool_text);
    if let Err(error) = spec
        .store
        .append_message(
            &spec.session_id,
            Some(&spec.run_id),
            "tool",
            &content.to_json(),
            None,
            None,
            None,
        )
        .await
    {
        tracing::warn!(%error, "工具结果落库失败");
    }
    messages.push(ChatMessage {
        role: Role::Tool,
        content: tool_text,
        tool_calls: Vec::new(),
        tool_call_id: Some(call.id.clone()),
        tool_name: Some(call.name.clone()),
    });
    // 循环检测：同签名 + 同结果连续重复。
    if spec.loop_threshold > 0 {
        let verdict = {
            let mut loops = match spec.loops.lock() {
                Ok(guard) => guard,
                Err(_) => return ToolSignal::Continue,
            };
            let verdict = loops.observe(
                &call.name,
                &json!({ "arguments": call.arguments }),
                &workdir_text,
                &outcome.output,
                spec.loop_threshold,
            );
            match verdict {
                LoopVerdict::Repeated { signature, count } => {
                    if matches!(spec.loop_action, LoopAction::Notice)
                        && loops.should_nudge(&signature)
                    {
                        Some((signature, true, count))
                    } else {
                        Some((signature, false, count))
                    }
                }
                LoopVerdict::Ok => None,
            }
        };
        if let Some((signature, fresh, count)) = verdict {
            publish(
                spec,
                Channel::System,
                "notice",
                "run_manager",
                json!({
                    "code": "loop_detected",
                    "text": format!("检测到重复调用（同一工具同一参数同一结果连续 {count} 次）"),
                    "level": "warn",
                    "signature": signature,
                }),
            );
            match spec.loop_action {
                LoopAction::Notice => {
                    if fresh {
                        messages.push(ChatMessage::user(
                            "你刚才重复了同一个调用并得到同样结果。请换一种做法，或直接说明结论；不要重复同样的调用。",
                        ));
                    }
                }
                LoopAction::Pause => {
                    return ToolSignal::Pause { signature };
                }
                LoopAction::Fail => {
                    return ToolSignal::Fail { signature };
                }
            }
        }
    }
    ToolSignal::Continue
}

/// 拦截子代理编排工具（spawn_subagent/list/get/steer/cancel/traces）。
pub(super) async fn handle_subagent_tool(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    call: &wc_llm::ToolCall,
) -> Option<ToolSignal> {
    if !spec.subagent_tools || !crate::subagents::SUBAGENT_TOOLS.contains(&call.name.as_str()) {
        return None;
    }
    let (output, ok) = match spec.subagent_handler.clone() {
        Some(handler) => {
            if call.name == crate::subagents::SPAWN_SUBAGENT_TOOL && !spec.spawn_subagent_allowed {
                (
                    "已达到子代理最大嵌套深度，不能再派生子代理".to_string(),
                    false,
                )
            } else {
                match handler.call(&call.name, &call.arguments).await {
                    Ok(text) => (text, true),
                    Err(error) => (format!("子代理工具失败: {error}"), false),
                }
            }
        }
        None => ("子代理模式未启用".to_string(), false),
    };
    append_internal_tool_result(spec, messages, call, &output, ok, "subagent_manager").await;
    Some(ToolSignal::Continue)
}

/// 拦截任务白板工具（仅 `spec.board_tools = true` 时生效）。
pub(super) async fn handle_board_tool(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    call: &wc_llm::ToolCall,
) -> Option<ToolSignal> {
    if !spec.board_tools
        || !matches!(
            call.name.as_str(),
            crate::board::BOARD_LIST_TOOL
                | crate::board::BOARD_CREATE_TOOL
                | crate::board::BOARD_UPDATE_TOOL
                | crate::board::BOARD_FINDING_TOOL
        )
    {
        return None;
    }
    let args: Value = if call.arguments.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}))
    };
    let (output, ok) = match call.name.as_str() {
        crate::board::BOARD_LIST_TOOL => {
            let filter = args.get("status").and_then(|v| v.as_str()).map(str::trim);
            match spec.store.board_list_tasks(&spec.root_session_id).await {
                Ok(tasks) => {
                    let tasks: Vec<Value> = tasks
                        .into_iter()
                        .filter(|task| filter.is_none_or(|status| task.status == status))
                        .map(|task| {
                            json!({
                                "id": task.id,
                                "node": task.plan_node_key,
                                "title": task.title,
                                "status": task.status,
                                "owner": task.owner,
                                "acceptance": task.acceptance,
                                "result_summary": task.result_summary,
                                "review_note": task.review_note,
                            })
                        })
                        .collect();
                    let findings = spec
                        .store
                        .board_list_findings(&spec.root_session_id)
                        .await
                        .unwrap_or_default();
                    let findings: Vec<Value> = findings
                        .into_iter()
                        .take(20)
                        .map(|item| json!({"kind": item.kind, "content": item.content, "task_id": item.task_id}))
                        .collect();
                    (
                        serde_json::to_string_pretty(
                            &json!({"tasks": tasks, "findings": findings}),
                        )
                        .unwrap_or_else(|_| "{}".to_string()),
                        true,
                    )
                }
                Err(error) => (format!("读取任务白板失败: {error}"), false),
            }
        }
        crate::board::BOARD_CREATE_TOOL => {
            let title = args
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if title.is_empty() {
                ("缺少 title".to_string(), false)
            } else {
                let task = crate::board::NewBoardTask {
                    session_id: spec.root_session_id.clone(),
                    run_id: Some(spec.run_id.clone()),
                    plan_node_key: None,
                    title: title.to_string(),
                    description: args
                        .get("description")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    acceptance: args
                        .get("acceptance")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    status: Some("pending".to_string()),
                    owner: args
                        .get("owner")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    priority: 0,
                    created_by: Some("executor".to_string()),
                    position: 0,
                };
                match spec.store.board_create_task(task).await {
                    Ok(Some(task)) => (
                        format!(
                            "已创建任务 {}（{}），状态 {}",
                            task.id, task.title, task.status
                        ),
                        true,
                    ),
                    Ok(None) => ("任务白板未启用".to_string(), false),
                    Err(error) => (format!("创建任务失败: {error}"), false),
                }
            }
        }
        crate::board::BOARD_UPDATE_TOOL => {
            let raw_id = args
                .get("task_id")
                .or_else(|| args.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let status = args.get("status").and_then(|v| v.as_str()).map(str::trim);
            if let Some(status) = status
                && !matches!(status, "in_progress" | "review" | "failed")
            {
                (
                    format!(
                        "status 只能是 in_progress / review / failed（验收通过/驳回由人工或验收器完成），收到: {status}"
                    ),
                    false,
                )
            } else {
                // 支持用任务 id 或计划节点键（T1）定位
                let resolved = match spec.store.board_list_tasks(&spec.root_session_id).await {
                    Ok(tasks) => tasks.into_iter().find(|task| {
                        task.id == raw_id || task.plan_node_key.as_deref() == Some(raw_id.as_str())
                    }),
                    Err(_) => None,
                };
                let Some(task) = resolved else {
                    let _ = append_internal_tool_result(
                        spec,
                        messages,
                        call,
                        &format!("未找到任务: {raw_id}"),
                        false,
                        "board",
                    )
                    .await;
                    return Some(ToolSignal::Continue);
                };
                let result_summary = args
                    .get("result_summary")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string);
                if status == Some("review") && result_summary.is_none() {
                    (
                        "status=review（提交验收）时必须填写 result_summary（结果概要）"
                            .to_string(),
                        false,
                    )
                } else {
                    let patch = crate::board::BoardTaskPatch {
                        title: None,
                        description: args
                            .get("description")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        acceptance: args
                            .get("acceptance")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        status: status.map(str::to_string),
                        owner: args
                            .get("owner")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        priority: None,
                        result_summary,
                        review_note: args
                            .get("review_note")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        position: None,
                    };
                    match spec.store.board_update_task(&task.id, patch).await {
                        Ok(Some(updated)) => (
                            format!(
                                "已更新任务 {}（{}）：状态 {}，结果概要：{}",
                                updated.id,
                                updated.title,
                                updated.status,
                                updated.result_summary.as_deref().unwrap_or("（无）")
                            ),
                            true,
                        ),
                        Ok(None) => ("任务白板未启用".to_string(), false),
                        Err(error) => (format!("更新任务失败: {error}"), false),
                    }
                }
            }
        }
        crate::board::BOARD_FINDING_TOOL => {
            let content = args
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if content.is_empty() {
                ("缺少 content".to_string(), false)
            } else {
                let finding = crate::board::NewBoardFinding {
                    session_id: spec.root_session_id.clone(),
                    run_id: Some(spec.run_id.clone()),
                    task_id: args
                        .get("task_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    kind: args
                        .get("kind")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    content: content.to_string(),
                    source: Some("executor".to_string()),
                };
                match spec.store.board_add_finding(finding).await {
                    Ok(Some(finding)) => (
                        format!(
                            "已共享情报 {}（{}）：{}",
                            finding.id,
                            finding.kind,
                            truncate_text(&finding.content, 120)
                        ),
                        true,
                    ),
                    Ok(None) => ("任务白板未启用".to_string(), false),
                    Err(error) => (format!("共享情报失败: {error}"), false),
                }
            }
        }
        _ => unreachable!(),
    };
    append_internal_tool_result(spec, messages, call, &output, ok, "board").await;
    Some(ToolSignal::Continue)
}

pub(super) async fn append_internal_tool_result(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    call: &wc_llm::ToolCall,
    output: &str,
    ok: bool,
    actor: &str,
) -> ToolSignal {
    publish(
        spec,
        Channel::Execution,
        "tool.call",
        actor,
        json!({ "tool_call_id": call.id, "tool_name": call.name, "args_digest": digest_args(&call.arguments), "risk": "low", "internal": true }),
    );
    publish(
        spec,
        Channel::Execution,
        "tool.result",
        "execution_manager",
        json!({ "tool_call_id": call.id, "tool_name": call.name, "status": if ok { "ok" } else { "error" }, "output_bytes": output.len(), "internal": true }),
    );
    let content = MessageContent::tool_result(&call.id, output);
    if let Err(error) = spec
        .store
        .append_message(
            &spec.session_id,
            Some(&spec.run_id),
            "tool",
            &content.to_json(),
            None,
            None,
            None,
        )
        .await
    {
        tracing::warn!(%error, "任务白板工具结果落库失败");
    }
    messages.push(ChatMessage {
        role: Role::Tool,
        content: output.to_string(),
        tool_calls: Vec::new(),
        tool_call_id: Some(call.id.clone()),
        tool_name: Some(call.name.clone()),
    });
    ToolSignal::Continue
}

/// `ask_question`：发 `execution.question.asked` 并挂起等人工回答（有超时）。
pub(super) async fn ask_user(spec: &RunSpec, call: &wc_llm::ToolCall, args: &Value) -> ToolOutcome {
    let prompt = match normalize_prompt(args) {
        Ok(prompt) => prompt,
        Err(message) => return ToolOutcome::failed(ErrorCode::ToolArgs, message),
    };
    let question_id = wc_core::ids::new_id("q");
    let expires_at_ms = wc_core::clock::now_ms() + spec.question_timeout.as_millis() as u64;
    publish(
        spec,
        Channel::Execution,
        "question.asked",
        "run_manager",
        json!({
            "question_id": question_id,
            "tool_call_id": call.id,
            "prompt": prompt,
            "expires_at_ms": expires_at_ms,
            "timeout_seconds": spec.question_timeout.as_secs(),
        }),
    );
    let request = QuestionRequest {
        question_id: question_id.clone(),
        session_id: spec.session_id.clone(),
        run_id: Some(spec.run_id.clone()),
        tool_call_id: call.id.clone(),
        prompt,
        expires_at_ms,
    };
    let answer = match spec.questions.clone() {
        Some(handler) => tokio::time::timeout(spec.question_timeout, handler.ask(request))
            .await
            .unwrap_or_default(),
        None => None,
    };
    match answer {
        Some(text) => {
            publish(
                spec,
                Channel::Execution,
                "question.answered",
                "run_manager",
                json!({
                    "question_id": question_id,
                    "tool_call_id": call.id,
                    "status": "answered",
                    "answer": text,
                }),
            );
            ToolOutcome::ok(format!("用户回答：{text}"))
        }
        None => {
            publish(
                spec,
                Channel::Execution,
                "question.answered",
                "run_manager",
                json!({
                    "question_id": question_id,
                    "tool_call_id": call.id,
                    "status": "timeout",
                }),
            );
            ToolOutcome::ok(
                "用户未回答（超时或无人值守）。请基于已有信息继续，或在回复里说明你需要什么信息。",
            )
        }
    }
}
